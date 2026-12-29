//! Consistent storage backups taken from the running node.
//!
//! A backup is a directory that holds one consistent snapshot copy per store
//! the node has open, plus a [`BACKUP_MANIFEST`] naming the stores and the
//! block range the copy was taken in. MDBX produces each copy atomically while
//! the node keeps running, so every store is a single point in time. Copying
//! the open directories at file level is not safe. `scripts/restore-backup.sh`
//! puts a backup directory back in place.

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
use neo_primitives::durable_fs::JournalLease;
use neo_primitives::time_provider::unix_secs;
use neo_storage::persistence::StoreCheckpoint;
use neo_system::NeoSystem;
use tracing::{error, info};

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

/// Plain files that sit next to the primary store's database files. MDBX
/// does not manage these sidecars, so a checkpoint alone would drop them and
/// the restored node would lose network/schema markers or pending journals.
const STORE_SIDE_FILES: [&str; 6] = [
    crate::startup::NETWORK_METADATA_FILE,
    crate::startup::VERSION_METADATA_FILE,
    crate::ops::schema_version::SCHEMA_METADATA_FILE,
    "oracle_pending.jsonl",
    "deferred_relay.jsonl",
    "anchors.jsonl",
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
/// `target` must not exist. Each provider flushes and checkpoints one store
/// at a time. A live index can include writes beyond the primary snapshot.
/// Verify the restored tips before serving traffic from indexed roles.
/// Until checkpoint_all succeeds, only the provider knows whether it created
/// the target. Keep completed copies on a manifest error for inspection.
pub(crate) fn create_backup(
    system: &NeoSystem,
    storage_path: Option<&str>,
    target: &Path,
) -> Result<BackupReport, String> {
    let target = absolute_target(target)?;
    if target.exists() || fs::symlink_metadata(&target).is_ok() {
        return Err(format!(
            "backup target {} already exists; a backup is never merged into an existing directory",
            target.display()
        ));
    }
    if let Some(storage_str) = storage_path {
        let resolved_storage = resolve_following_symlinks(Path::new(storage_str))?;
        let resolved_target = resolve_following_symlinks(&target)?;
        if restore::overlaps(&resolved_target, &resolved_storage) {
            return Err(format!(
                "backup target {} must not overlap active storage directory {}",
                target.display(),
                resolved_storage.display()
            ));
        }
    }

    let height_at_start = system.current_block_index();
    let hash_at_start = system.block_hash_at(height_at_start);
    let stores = system
        .store_provider()
        .checkpoint_all(&target)
        .map_err(|err| {
            format!(
                "failed to checkpoint the node's stores into {}: {err}",
                target.display()
            )
        })?;
    let height_at_end = system.current_block_index();

    let primary = primary_store(&stores, storage_path);

    // Checkpoint any live FlatHistoryStore under lock so `history_head.meta`,
    // `height_index.dat`, and segment files are captured atomically.
    if let Some(handlers) = system.state_commit_handlers()
        && let Some(history) = handlers.flat_history()
    {
        let res = if let Some((_, primary_path)) = primary {
            history.checkpoint(&primary_path.join("history"))
        } else {
            history.sync_durable()
        };
        if let Err(err) = res {
            let _ = fs::remove_dir_all(target);
            return Err(format!(
                "failed to checkpoint flat history for backup: {err}"
            ));
        }
    }

    if let Some((_, primary_path)) = primary
        && let Err(err) = copy_store_side_files(storage_path, primary_path)
    {
        let _ = fs::remove_dir_all(target);
        return Err(err);
    }

    let mut fields = manifest_fields(
        system,
        &stores,
        primary.map(|(index, _)| stores[index].name.as_str()),
        height_at_start,
        hash_at_start.as_ref().map(ToString::to_string),
        height_at_end,
    );
    for store in &stores {
        append_store_checksums(&store.name, &store.checkpoint_path, &mut fields)?;
    }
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

fn resolve_following_symlinks(path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("path is empty".to_string());
    }
    let abs = normalize_lexically(
        &std::path::absolute(path)
            .map_err(|err| format!("cannot resolve {}: {err}", path.display()))?,
    );
    let mut missing = Vec::new();
    let mut ancestor = abs.as_path();
    while !ancestor.exists() {
        let Some(name) = ancestor.file_name() else {
            return Ok(abs);
        };
        missing.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            return Ok(abs);
        };
        ancestor = parent;
    }
    let mut resolved = fs::canonicalize(ancestor).unwrap_or_else(|_| ancestor.to_path_buf());
    for part in missing.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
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

pub(super) fn copy_file_durable(src: &Path, dst: &Path) -> Result<(), String> {
    let mut reader =
        fs::File::open(src).map_err(|err| format!("failed to open {}: {err}", src.display()))?;
    let mut writer = fs::File::create(dst)
        .map_err(|err| format!("failed to create {}: {err}", dst.display()))?;
    std::io::copy(&mut reader, &mut writer).map_err(|err| {
        format!(
            "failed to copy {} to {}: {err}",
            src.display(),
            dst.display()
        )
    })?;
    writer
        .sync_all()
        .map_err(|err| format!("failed to sync {}: {err}", dst.display()))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<usize, String> {
    fs::create_dir_all(dst)
        .map_err(|err| format!("failed to create directory {}: {err}", dst.display()))?;
    let mut copied = 0usize;
    let mut last_file: Option<PathBuf> = None;
    let entries = fs::read_dir(src)
        .map_err(|err| format!("failed to read directory {}: {err}", src.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|err| format!("failed to read entry in {}: {err}", src.display()))?;
        let file_type = entry
            .file_type()
            .map_err(|err| format!("failed to inspect {}: {err}", entry.path().display()))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            copied += copy_dir_recursive(&from, &to)?;
        } else if file_type.is_file() {
            copy_file_durable(&from, &to)?;
            last_file = Some(to);
            copied += 1;
        } else {
            return Err(format!("unsupported backup file type: {}", from.display()));
        }
    }
    if let Some(ref file_path) = last_file {
        neo_primitives::durable_fs::sync_parent_directory(file_path)
            .map_err(|err| format!("failed to sync directory {}: {err}", dst.display()))?;
    }
    Ok(copied)
}

fn sha256_file_hex(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut file = fs::File::open(path)
        .map_err(|err| format!("failed to open {} for checksum: {err}", path.display()))?;
    let mut hasher = neo_cryptography::Sha256Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|err| format!("failed to read {} for checksum: {err}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(neo_cryptography::Hex::encode(hasher.finalize()))
}

fn collect_store_files(
    store_name: &str,
    root: &Path,
    current: &Path,
    out: &mut Vec<(String, String)>,
) -> Result<(), String> {
    let entries = fs::read_dir(current)
        .map_err(|err| format!("failed to read directory {}: {err}", current.display()))?;
    let mut paths = entries
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|err| format!("failed to enumerate {}: {err}", current.display()))?;
    paths.sort();
    for path in paths {
        let kind = fs::symlink_metadata(&path)
            .map_err(|err| format!("failed to inspect {}: {err}", path.display()))?
            .file_type();
        if kind.is_dir() {
            collect_store_files(store_name, root, &path, out)?;
        } else if kind.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|err| format!("failed to relativize {}: {err}", path.display()))?;
            let rel_posix = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let digest = sha256_file_hex(&path)?;
            out.push((format!("sha256.{store_name}/{rel_posix}"), digest));
        } else {
            return Err(format!("unsupported backup file type: {}", path.display()));
        }
    }
    Ok(())
}

fn append_store_checksums(
    store_name: &str,
    checkpoint_path: &Path,
    fields: &mut Vec<(String, String)>,
) -> Result<(), String> {
    collect_store_files(store_name, checkpoint_path, checkpoint_path, fields)
}

fn copy_store_side_files(storage_path: Option<&str>, primary_copy: &Path) -> Result<(), String> {
    let source = storage_path
        .map(Path::new)
        .ok_or_else(|| "the node runs without a storage path".to_string())?;
    let mut copied = 0;
    for name in STORE_SIDE_FILES {
        let from = source.join(name);
        if !from
            .try_exists()
            .map_err(|err| format!("failed to inspect {}: {err}", from.display()))?
        {
            continue;
        }
        copy_file_durable(&from, &primary_copy.join(name))?;
        copied += 1;
    }
    let entries = fs::read_dir(source)
        .map_err(|err| format!("failed to read directory {}: {err}", source.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|err| format!("failed to enumerate {}: {err}", source.display()))?;
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();
        if name_str.starts_with("consensus-watermark-") && name_str.ends_with(".jsonl") {
            let from = entry.path();
            let kind = entry
                .file_type()
                .map_err(|err| format!("failed to inspect {}: {err}", from.display()))?;
            if !kind.is_file() {
                return Err(format!(
                    "expected a signing watermark file: {}",
                    from.display()
                ));
            }
            let dst_file = primary_copy.join(&file_name);
            copy_file_durable(&from, &dst_file)?;
            copied += 1;
        }
    }
    if copied > 0 {
        neo_primitives::durable_fs::sync_parent_directory(&primary_copy.join("network.meta"))
            .map_err(|err| format!("failed to sync {}: {err}", primary_copy.display()))?;
    }
    let history_src = source.join("history");
    let history_dst = primary_copy.join("history");
    if history_src
        .try_exists()
        .map_err(|err| format!("failed to inspect {}: {err}", history_src.display()))?
        && !history_dst.exists()
    {
        copied += copy_dir_recursive(&history_src, &history_dst)?;
    }
    if copied > 0 {
        info!(
            target: "neo",
            files = copied,
            "storage marker and sidecar files added to the backup"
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
    neo_primitives::durable_fs::write_file_durable(path, text.as_bytes())
        .map_err(|err| format!("failed to write {}: {err}", path.display()))
}

/// Reject ambiguous keys so shell and native restores use the same inventory.
pub(crate) fn read_manifest(
    path: &Path,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let text = fs::read_to_string(path)
        .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    let mut fields = std::collections::BTreeMap::new();
    for line in text.lines() {
        // Keep path values verbatim, including legal trailing spaces.
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("{} holds a line without '=': {line}", path.display()))?;
        if key.is_empty() || fields.insert(key.to_string(), value.to_string()).is_some() {
            return Err(format!("empty or duplicate manifest key '{key}'"));
        }
    }
    let format = fields.get("format");
    if format.map(String::as_str) != Some(MANIFEST_FORMAT) {
        return Err(format!(
            "{} is not a neo-rs backup manifest (format={})",
            path.display(),
            format.map_or("<missing>", String::as_str)
        ));
    }
    Ok(fields)
}

fn validate_store_name(name: &str) -> Result<(), String> {
    let mut components = Path::new(name).components();
    let Some(std::path::Component::Normal(_)) = components.next() else {
        return Err(format!("unsafe store name in backup manifest: '{name}'"));
    };
    if components.next().is_some() || name.contains('/') || name.contains('\\') {
        return Err(format!("unsafe store name in backup manifest: '{name}'"));
    }
    Ok(())
}

/// Validates a backup directory's manifest, MDBX database presence, and every
/// recorded `sha256.*` file checksum. Returns the number of verified files.
pub(crate) fn verify_backup(backup_dir: &Path) -> Result<usize, String> {
    let manifest_path = backup_dir.join(BACKUP_MANIFEST);
    if !manifest_path.is_file() {
        return Err(format!(
            "{} is not a neo-rs backup (missing {})",
            backup_dir.display(),
            BACKUP_MANIFEST
        ));
    }
    let fields = read_manifest(&manifest_path)?;
    let stores_raw = fields
        .get("stores")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "backup manifest lists no stores".to_string())?;
    let mut stores = std::collections::HashSet::new();
    let mut discovered = std::collections::BTreeSet::new();
    for name in stores_raw.split(',') {
        validate_store_name(name)?;
        if !stores.insert(name) {
            return Err(format!("duplicate store in backup manifest: '{name}'"));
        }
        let store_dir = backup_dir.join(name);
        let meta = fs::symlink_metadata(&store_dir).map_err(|err| {
            format!(
                "backup store directory missing or unreadable {}: {err}",
                store_dir.display()
            )
        })?;
        if !meta.file_type().is_dir() {
            return Err(format!(
                "backup store entry is not a real directory: {}",
                store_dir.display()
            ));
        }
        if !store_dir.join("mdbx.dat").is_file() {
            return Err(format!(
                "backup store '{}' is missing mdbx.dat at {}",
                name,
                store_dir.display()
            ));
        }
        let required = format!("sha256.{name}/mdbx.dat");
        if !fields.contains_key(&required) {
            return Err(format!(
                "backup manifest is missing required checksum entry '{required}'"
            ));
        }
        collect_store_rel_paths(name, &store_dir, &store_dir, &mut discovered)?;
    }

    let mut verified = 0usize;
    for (key, expected_hex) in &fields {
        let Some(rel) = key.strip_prefix("sha256.") else {
            continue;
        };
        let mut has_component = false;
        let is_safe_rel = !rel.is_empty()
            && !rel.contains('\\')
            && Path::new(rel).components().all(|c| {
                has_component = true;
                matches!(c, std::path::Component::Normal(_))
            })
            && has_component;
        if !is_safe_rel {
            return Err(format!("unsafe path in backup checksum key '{key}'"));
        }
        if !discovered.remove(rel) {
            return Err(format!(
                "backup checksum entry '{key}' does not match any regular file in a declared store"
            ));
        }
        let file_path = backup_dir.join(rel);
        let file_meta = fs::symlink_metadata(&file_path)
            .map_err(|err| format!("backup file unreadable for '{key}': {err}"))?;
        if !file_meta.file_type().is_file() {
            return Err(format!(
                "backup file is not a regular file for checksum entry '{key}': {}",
                file_path.display()
            ));
        }
        let actual_hex = sha256_file_hex(&file_path)?;
        if !actual_hex.eq_ignore_ascii_case(expected_hex) {
            return Err(format!(
                "SHA-256 mismatch for {}: expected {expected_hex}, got {actual_hex}",
                file_path.display()
            ));
        }
        verified += 1;
    }
    if let Some(extra) = discovered.into_iter().next() {
        return Err(format!(
            "backup contains unhashed file missing from manifest: '{extra}'"
        ));
    }
    Ok(verified)
}

fn collect_store_rel_paths(
    store_name: &str,
    root: &Path,
    current: &Path,
    out: &mut std::collections::BTreeSet<String>,
) -> Result<(), String> {
    let entries = fs::read_dir(current)
        .map_err(|err| format!("failed to read directory {}: {err}", current.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|err| format!("failed to enumerate {}: {err}", current.display()))?;
        let path = entry.path();
        let kind = fs::symlink_metadata(&path)
            .map_err(|err| format!("failed to inspect {}: {err}", path.display()))?
            .file_type();
        if kind.is_dir() {
            collect_store_rel_paths(store_name, root, &path, out)?;
        } else if kind.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|err| format!("failed to relativize {}: {err}", path.display()))?;
            let rel_posix = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.insert(format!("{store_name}/{rel_posix}"));
        } else {
            return Err(format!("unsupported backup file type: {}", path.display()));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum StoreKind {
    Local,
    Snapshot,
    NestedSnapshot,
}

/// Only top-level consensus watermarks have a merge rule. A renamed directory
/// would strand any other signer journal, including its local ownership marker.
/// Inspect every store before moving the first one. Never acquire a missing
/// sidecar: older snapshots and dry runs must not create leases.
fn check_signing_records(
    root: &Path,
    store: StoreKind,
    leases: &mut Vec<(OsString, JournalLease)>,
) -> Result<(), String> {
    let inspect = |err| {
        format!(
            "cannot inspect signing state under {}: {err}",
            root.display()
        )
    };
    let snapshot = store != StoreKind::Local;
    if !snapshot && !root.try_exists().map_err(inspect)? {
        return Ok(());
    }
    if !fs::symlink_metadata(root).map_err(inspect)?.is_dir() {
        return Err(format!(
            "restore store must be a real directory: {}",
            root.display()
        ));
    }
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).map_err(inspect)? {
            let entry = entry.map_err(inspect)?;
            let kind = entry.file_type().map_err(inspect)?;
            let path = entry.path();
            if snapshot && !kind.is_file() && !kind.is_dir() {
                return Err(format!("unsupported backup file type: {}", path.display()));
            }
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy();
            let journal = name.strip_suffix(".lease").unwrap_or(&name);
            let watermark =
                journal.starts_with("consensus-watermark-") && journal.ends_with(".jsonl");
            if journal.ends_with(".watermark.jsonl")
                || journal == "double-sign-watermark.jsonl"
                || (watermark
                    && (dir != root || store == StoreKind::NestedSnapshot || !kind.is_file()))
                || (name.ends_with(".lease") && (!watermark || snapshot || !kind.is_file()))
            {
                return Err(format!(
                    "cannot replace or import signing state at {}. Restore chain data separately with --to and preserve the original signer directory",
                    path.display()
                ));
            }
            if kind.is_dir() {
                dirs.push(path);
            } else if name.ends_with(".lease") {
                let lease = JournalLease::acquire(&path.with_extension("")).map_err(|err| {
                    format!("cannot lock signing watermark {}: {err}. Stop the signer and check its original journal", path.display())
                })?;
                if !lease.initialized() {
                    return Err(format!("incomplete signing lease at {}", path.display()));
                }
                leases.push((file_name, lease));
            }
        }
    }
    Ok(())
}

/// Merges lines from `existing_wm` into `restored_wm` without deleting any
/// pre-existing watermark records, ensuring a restore never rolls back a
/// higher local dBFT/StateRoot double-sign watermark.
fn parse_watermark_lines(path: &Path) -> Result<Vec<String>, String> {
    let raw = fs::read_to_string(path)
        .map_err(|err| format!("failed to read watermark {}: {err}", path.display()))?;
    let ends_with_newline = raw.ends_with('\n');
    let mut lines = Vec::new();
    let segments: Vec<&str> = raw.split('\n').collect();
    let is_jsonl = segments.iter().any(|s| s.trim_start().starts_with('{'));
    let last_idx = segments.len().saturating_sub(1);
    for (idx, seg) in segments.into_iter().enumerate() {
        let trimmed = seg.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !is_jsonl {
            lines.push(trimmed.to_string());
            continue;
        }
        let is_unterminated_tail = !ends_with_newline && idx == last_idx;
        match serde_json::from_str::<serde_json::Value>(trimmed) {
            Ok(serde_json::Value::Object(_)) => lines.push(trimmed.to_string()),
            Ok(_) | Err(_) if is_unterminated_tail => {}
            Ok(_) => {
                return Err(format!(
                    "corrupt non-object watermark record in {} at line {}",
                    path.display(),
                    idx + 1
                ));
            }
            Err(err) => {
                return Err(format!(
                    "corrupt watermark record in {} at line {}: {err}",
                    path.display(),
                    idx + 1
                ));
            }
        }
    }
    Ok(lines)
}

fn preserve_higher_watermark_file(existing_wm: &Path, restored_wm: &Path) -> Result<(), String> {
    let existing_lines = parse_watermark_lines(existing_wm)?;
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut merged = Vec::new();
    if restored_wm.is_file() {
        for line in parse_watermark_lines(restored_wm)? {
            if seen.insert(line.clone()) {
                merged.push(line);
            }
        }
    }
    for line in existing_lines {
        if seen.insert(line.clone()) {
            merged.push(line);
        }
    }
    let mut out = merged.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    neo_primitives::durable_fs::write_file_durable(restored_wm, out.as_bytes()).map_err(|err| {
        format!(
            "failed to write merged watermark {}: {err}",
            restored_wm.display()
        )
    })
}

/// Merge from the directory that actually moved, including writes completed
/// after the initial inspection. Never skip an unreadable entry.
fn merge_signing_records(
    old: &Path,
    staged: &Path,
    leases: &[(OsString, JournalLease)],
) -> Result<(), String> {
    let inspect = |err| {
        format!(
            "cannot inspect signing watermarks at {}: {err}",
            old.display()
        )
    };
    for entry in fs::read_dir(old).map_err(inspect)? {
        let entry = entry.map_err(inspect)?;
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if name.starts_with("consensus-watermark-") && name.ends_with(".jsonl") {
            preserve_higher_watermark_file(&entry.path(), &staged.join(file_name))?;
        }
    }
    // Preserve the local missing-journal check even before the next startup.
    // Recreate only validated, held markers. Never copy an ownership handle
    // or manufacture a marker from an older or imported journal alone.
    for (name, _lease) in leases {
        let journal = staged.join(name).with_extension("");
        if !old.join(name).with_extension("").is_file() || !journal.is_file() {
            return Err("missing local signing watermark during restore".into());
        }
        JournalLease::acquire(&journal)
            .and_then(|mut replacement| replacement.mark_initialized())
            .map_err(|err| format!("cannot renew local signing lease: {err}"))?;
    }
    Ok(())
}

mod restore;
pub(crate) use restore::restore_backup;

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
mod signing_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use neo_protocol::ProtocolSettings;
    use tempfile::TempDir;

    #[test]
    fn backup_requires_a_readable_inventory_of_signing_watermarks() {
        let tmp = TempDir::new().unwrap();
        let copy = tmp.path().join("copy");
        fs::create_dir(&copy).unwrap();
        let live = tmp.path().join("live");
        let path = live.to_str().unwrap();
        assert!(copy_store_side_files(Some(path), &copy).is_err());
        fs::create_dir(&live).unwrap();
        copy_store_side_files(Some(path), &copy).unwrap();
        let name = "consensus-watermark-00000007.jsonl";
        fs::create_dir(live.join(name)).unwrap();
        let error = copy_store_side_files(Some(path), &copy).unwrap_err();
        assert!(error.contains(name), "{error}");
        fs::remove_dir(live.join(name)).unwrap();
        fs::write(live.join(name), b"marker").unwrap();
        copy_store_side_files(Some(path), &copy).unwrap();
        assert_eq!(fs::read(copy.join(name)).unwrap(), b"marker");
    }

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
            ("store.store".to_string(), "/root/archive=x,y ".to_string()),
        ];
        write_manifest(&path, &fields).expect("write manifest");

        let read = read_manifest(&path).expect("read manifest");
        assert_eq!(read["store.store"], "/root/archive=x,y ");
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
    async fn losing_a_backup_target_race_preserves_the_other_copy() {
        use neo_storage::persistence::{Store, StoreProvider, providers::MemoryStoreProvider};
        use neo_storage::{StorageError, StorageResult};
        use std::sync::Arc;

        struct Contended;
        impl StoreProvider for Contended {
            fn name(&self) -> &str {
                "Contended"
            }

            fn get_store(&self, path: &str) -> StorageResult<Arc<dyn Store>> {
                MemoryStoreProvider.get_store(path)
            }

            fn checkpoint_all(&self, target: &Path) -> StorageResult<Vec<StoreCheckpoint>> {
                // Another job claims the target after the node's preflight.
                fs::create_dir(target).unwrap();
                fs::write(target.join(BACKUP_MANIFEST), b"other copy").unwrap();
                Err(StorageError::invalid_operation("already exists"))
            }
        }

        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("backup");
        let system =
            NeoSystem::new(ProtocolSettings::default(), Some(Arc::new(Contended)), None).unwrap();
        let err = create_backup(&system, None, &target).unwrap_err();
        system.shutdown().await.unwrap();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(
            fs::read(target.join(BACKUP_MANIFEST)).unwrap(),
            b"other copy"
        );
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

/// Backup and restore drill on a node backed by real MDBX stores. It takes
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
    async fn backup_store_labels_round_trip_delimiters_and_duplicates() {
        let tmp = TempDir::new().unwrap();
        let live = tmp.path().join("Ledger,2026");
        let system = open_node(&ProtocolSettings::default(), &live);
        let provider = system.store_provider();
        let paths = ["log=index", "store", "App Logs", "other/App Logs"];
        let handles: Vec<_> = paths
            .iter()
            .map(|p| provider.get_store(&path_text(&tmp.path().join(p))).unwrap())
            .collect();
        for (index, handle) in handles.iter().enumerate() {
            commit_row(handle, (index + 1) as u8);
        }
        let backup = tmp.path().join("snapshot");
        let report = create_backup(&system, Some(&path_text(&live)), &backup).unwrap();
        assert_eq!(report.stores.len(), 5);
        let manifest = read_manifest(&backup.join(BACKUP_MANIFEST)).unwrap();
        assert_eq!(
            manifest["stores"],
            "store,store-2,store-3,App Logs,App Logs-2"
        );
        assert_eq!(manifest["primary_store"], "store");
        for store in &report.stores {
            assert_eq!(
                manifest[&format!("store.{}", store.name)],
                path_text(&store.source_path)
            );
        }
        verify_backup(&backup).unwrap();
        let out = tmp.path().join("restored");
        restore_backup(&backup, Some(&out), false).unwrap();
        for store in &report.stores {
            assert!(out.join(&store.name).join("mdbx.dat").is_file());
        }
        drop(handles);
        system.shutdown().await.unwrap();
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
        let live_stat = crate::ops::store_stat::measure(&system, Some(&path_text(&live)))
            .expect("live mdbx stat");
        assert_eq!(live_stat.stores.len(), 1);
        assert!(live_stat.stores[0].entries > 0);

        let target = tmp.path().join("backup_mdbx");
        let report = create_backup(&system, Some(&path_text(&live)), &target).expect("mdbx backup");
        assert_eq!(report.stores.len(), 1);
        assert_eq!(report.block_height_at_start, 0);

        let chain_copy = report.stores[0].checkpoint_path.clone();
        // Verify offline read-only `--db-stat` auto-detects the hybrid MDBX checkpoint.
        let offline_stat = crate::ops::store_stat::measure_read_only(&path_text(&chain_copy))
            .expect("offline db-stat");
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

    #[test]
    fn watermark_merge_drops_torn_eof_and_rejects_mid_file_corrupt() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let existing = tmp.path().join("existing.jsonl");
        let restored = tmp.path().join("restored.jsonl");
        fs::write(&existing, "{\"view\":2}\n{\"view\":3").expect("existing");
        fs::write(&restored, "{\"view\":1}\n").expect("restored");
        preserve_higher_watermark_file(&existing, &restored).expect("merge");
        let merged = fs::read_to_string(&restored).expect("read merged");
        assert_eq!(merged, "{\"view\":1}\n{\"view\":2}\n");

        fs::write(&existing, "{\"view\":2}\n{bad\n{\"view\":3}\n").expect("corrupt");
        assert!(preserve_higher_watermark_file(&existing, &restored).is_err());
    }

    #[test]
    fn create_backup_rejects_nested_nonexistent_target_under_storage() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let storage = tmp.path().join("data");
        fs::create_dir_all(&storage).expect("storage");
        let nested = storage.join("history").join("new_sub").join("snap1");
        let resolved_storage = restore::destination(&storage).expect("storage dst");
        let resolved_target = restore::destination(&nested).expect("nested dst");
        assert!(restore::overlaps(&resolved_target, &resolved_storage));
    }

    #[test]
    fn verify_backup_rejects_extra_unhashed_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store_dir = tmp.path().join("store");
        fs::create_dir_all(&store_dir).expect("store dir");
        fs::write(store_dir.join("mdbx.dat"), b"data").expect("mdbx.dat");
        let digest = sha256_file_hex(&store_dir.join("mdbx.dat")).expect("hash");
        write_manifest(
            &tmp.path().join(BACKUP_MANIFEST),
            &[
                ("format".to_string(), MANIFEST_FORMAT.to_string()),
                ("stores".to_string(), "store".to_string()),
                ("sha256.store/mdbx.dat".to_string(), digest),
            ],
        )
        .expect("manifest");
        assert_eq!(verify_backup(tmp.path()).expect("valid backup"), 1);

        fs::write(store_dir.join("extra.bin"), b"rogue").expect("extra");
        let err = verify_backup(tmp.path()).expect_err("extra file rejected");
        assert!(err.contains("unhashed"), "{err}");
    }
}
