//! Offline restore. Stage every copy before moving any live directory. If a
//! later handoff fails, reverse all earlier handoffs in the opposite order.
//! The operator must stop writers throughout, including during rollback.
use super::*;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use tempfile::TempDir;

struct Target {
    name: String,
    src: PathBuf,
    dst: PathBuf,
    /// Relative path in the restored tree -> independent snapshot directory.
    nested: BTreeMap<PathBuf, PathBuf>,
    leases: Vec<(OsString, JournalLease)>,
    writer_locks: Vec<neo_primitives::durable_fs::ExclusiveFileLock>,
}

fn acquire_writer_lock(
    dir: &Path,
    label: &str,
) -> Result<neo_primitives::durable_fs::ExclusiveFileLock, String> {
    let lock = dir.join(crate::startup::STORE_WRITER_LOCK);
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock)
        .map_err(|err| format!("cannot open {label} writer lock {}: {err}", lock.display()))?;
    if !file
        .metadata()
        .map_err(|err| {
            format!(
                "cannot inspect {label} writer lock {}: {err}",
                lock.display()
            )
        })?
        .is_file()
    {
        return Err(format!("expected a regular {label} writer lock file"));
    }
    match neo_primitives::durable_fs::ExclusiveFileLock::try_acquire(file) {
        Ok(guard) => Ok(guard),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!(
            "database '{label}' is already in use at {}. Stop its writer before restoring",
            dir.display()
        )),
        Err(std::fs::TryLockError::Error(err)) => Err(format!(
            "cannot lock {label} database at {}: {err}",
            dir.display()
        )),
    }
}

fn acquire_target_writer_locks(
    name: &str,
    nested: &BTreeMap<PathBuf, PathBuf>,
    writer_locks: &mut Vec<neo_primitives::durable_fs::ExclusiveFileLock>,
    root: &Path,
) -> Result<(), String> {
    if occupied(root)? {
        if !fs::symlink_metadata(root).is_ok_and(|m| m.is_dir()) {
            return Err(format!("not a real directory: {}", root.display()));
        }
        writer_locks.push(acquire_writer_lock(root, name)?);
    }
    for slot in nested.keys() {
        let nested_dir = root.join(slot);
        if occupied(&nested_dir)? {
            if !fs::symlink_metadata(&nested_dir).is_ok_and(|m| m.is_dir()) {
                return Err(format!(
                    "nested target is not a real directory: {}",
                    nested_dir.display()
                ));
            }
            writer_locks.push(acquire_writer_lock(&nested_dir, name)?);
        }
    }
    Ok(())
}

fn occupied(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("cannot inspect {}: {err}", path.display())),
    }
}

// Resolve existing parents without creating new directories during dry-run.
// Use the resulting path for both comparison and publication.
pub(super) fn destination(path: &Path) -> Result<PathBuf, String> {
    let abs = absolute_target(path)?;
    if occupied(&abs)? && !fs::symlink_metadata(&abs).is_ok_and(|m| m.is_dir()) {
        return Err(format!(
            "restore target must be a real directory: {}",
            abs.display()
        ));
    }
    for ancestor in abs.ancestors() {
        if occupied(ancestor)? {
            let parent = fs::canonicalize(ancestor).map_err(|err| {
                format!(
                    "cannot resolve restore destination {}: {err}",
                    abs.display()
                )
            })?;
            if !parent.is_dir() {
                return Err(format!("not a directory: {}", parent.display()));
            }
            let dst = if ancestor == abs {
                parent
            } else {
                parent.join(abs.strip_prefix(ancestor).expect("ancestor"))
            };
            if dst.file_name().is_none() {
                return Err("cannot replace filesystem root".into());
            }
            return Ok(dst);
        }
    }
    Err(format!(
        "no parent for restore destination {}",
        abs.display()
    ))
}

pub(super) fn overlaps(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    let (a, b) = (
        PathBuf::from(a.to_string_lossy().to_lowercase()),
        PathBuf::from(b.to_string_lossy().to_lowercase()),
    );
    #[cfg(windows)]
    let (a, b) = (a.as_path(), b.as_path());
    a.starts_with(b) || b.starts_with(a)
}

// v1 manifests name the original paths. Match only the node's default slots,
// independent of store labels and of the restoring host's plugin settings.
fn nested_slots(network: Option<&str>) -> Vec<PathBuf> {
    let mut slots = vec![PathBuf::from("ConsensusState")];
    if let Some(raw) = network
        && let Ok(magic) = raw.parse::<u32>()
        && magic.to_string() == raw
    {
        for (plugin, prefix) in [
            ("ApplicationLogs", "ApplicationLogs"),
            ("TokensTracker", "TokensBalanceData"),
            ("StateReads", "StateReads"),
        ] {
            slots.push(
                Path::new("Plugins")
                    .join(plugin)
                    .join(format!("{prefix}_{magic:08X}")),
            );
        }
    }
    slots
}

fn check_slot(root: &Path, slot: &Path) -> Result<(), String> {
    let dest = root.join(slot);
    let mut path = root.to_path_buf();
    for component in slot {
        path.push(component);
        if occupied(&path)?
            && (path == dest || !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()))
        {
            return Err(format!(
                "primary snapshot already contains {}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn targets(source: &Path, to: Option<&Path>) -> Result<Vec<Target>, String> {
    let fields = read_manifest(&source.join(BACKUP_MANIFEST))?;
    let stores = fields
        .get("stores")
        .ok_or("backup manifest lists no stores")?;
    let mut plan = Vec::new();
    for name in stores.split(',') {
        validate_store_name(name)?;
        let orig = fields
            .get(&format!("store.{name}"))
            .ok_or_else(|| format!("manifest missing original path for store '{name}'"))?;
        let dst = match to {
            Some(root) => destination(&root.join(name))?,
            None => destination(Path::new(orig))?,
        };
        if overlaps(&dst, source) {
            return Err(format!(
                "refusing to restore store '{name}' overlapping backup directory ({} <-> {})",
                dst.display(),
                source.display()
            ));
        }
        plan.push(Target {
            name: name.to_owned(),
            src: source.join(name),
            dst,
            nested: BTreeMap::new(),
            leases: Vec::new(),
            writer_locks: Vec::new(),
        });
    }

    // Stage nested stores with the primary so they move and roll back as one
    // tree. Explicit --to always produces independent store directories.
    if to.is_none()
        && let Some(primary) = fields.get("primary_store").filter(|p| !p.is_empty())
    {
        let parent = plan
            .iter()
            .find(|s| s.name == *primary)
            .ok_or_else(|| format!("unknown primary store '{primary}'"))?;
        let root = parent.dst.clone();
        let mut nested = BTreeMap::new();
        for slot in nested_slots(fields.get("network_magic").map(String::as_str)) {
            let dst = root.join(&slot);
            if let Some(index) = plan.iter().position(|s| s.dst == dst) {
                // A duplicate stays in the plan and fails the overlap check.
                nested.insert(slot, plan.remove(index).src);
            }
        }
        plan.iter_mut()
            .find(|s| s.name == *primary)
            .expect("primary still present")
            .nested = nested;
    }
    for (i, target) in plan.iter().enumerate() {
        for other in &plan[..i] {
            if overlaps(&target.dst, &other.dst) {
                return Err(format!(
                    "store destinations overlap: {} and {}. Use --to for separate directories",
                    target.dst.display(),
                    other.dst.display()
                ));
            }
        }
    }
    for target in &mut plan {
        check_signing_records(&target.src, StoreKind::Snapshot, &mut target.leases)?;
        for (slot, src) in &target.nested {
            check_slot(&target.src, slot)?;
            check_signing_records(src, StoreKind::NestedSnapshot, &mut target.leases)?;
        }
        check_signing_records(&target.dst, StoreKind::Local, &mut target.leases)?;
    }
    Ok(plan)
}

// Observe directory identity across separate publication steps. In particular,
// rollback must never move a replacement created by somebody else into a
// temporary directory that will be discarded.
fn directory(path: &Path) -> Result<same_file::Handle, String> {
    if !fs::symlink_metadata(path).is_ok_and(|info| info.is_dir()) {
        return Err(format!(
            "directory changed during restore: {}",
            path.display()
        ));
    }
    same_file::Handle::from_path(path)
        .map_err(|err| format!("cannot identify {}: {err}", path.display()))
}

struct Staged {
    target: Target,
    scratch: TempDir,
    old: PathBuf,
    moved: bool,
    published: Option<same_file::Handle>,
}

impl Staged {
    fn new(target: Target, stamp: u64) -> Result<Self, String> {
        let Target {
            name,
            src,
            dst,
            nested,
            ..
        } = &target;
        let mut old_name = dst.file_name().expect("checked destination").to_owned();
        old_name.push(format!(".pre-restore-{stamp}"));
        let old = dst.with_file_name(old_name);
        let parent = dst.parent().expect("checked destination");
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "failed to create parent directory {}: {err}",
                parent.display()
            )
        })?;
        let scratch = tempfile::Builder::new()
            .prefix(".neo-restore-")
            .tempdir_in(parent)
            .map_err(|err| format!("cannot stage restore for '{name}': {err}"))?;
        let staged = scratch.path().join("store");
        copy_dir_recursive(src, &staged)
            .map_err(|err| format!("failed to stage store '{name}': {err}"))?;
        for (slot, snapshot) in nested {
            check_slot(&staged, slot)?;
            copy_dir_recursive(snapshot, &staged.join(slot))
                .map_err(|err| format!("failed to stage {}: {err}", slot.display()))?;
        }
        Ok(Self {
            target,
            scratch,
            old,
            moved: false,
            published: None,
        })
    }

    fn publish(&mut self) -> Result<(), String> {
        let Target {
            dst,
            leases,
            writer_locks,
            nested,
            name,
            ..
        } = &mut self.target;
        let staged = self.scratch.path().join("store");
        if occupied(dst)? {
            if occupied(&self.old)? {
                return Err(format!(
                    "previous restore directory already exists: {}",
                    self.old.display()
                ));
            }
            // Windows will not rename a directory containing an open lease or writer lock.
            // Reacquire both on the moved directory immediately after rename.
            #[cfg(windows)]
            {
                leases.clear();
                writer_locks.clear();
            }
            fs::rename(&*dst, &self.old).map_err(|err| {
                format!(
                    "failed to move {} to {}: {err}",
                    dst.display(),
                    self.old.display()
                )
            })?;
            self.moved = true;
            #[cfg(windows)]
            {
                check_signing_records(&self.old, StoreKind::Local, leases)?;
                acquire_target_writer_locks(name, nested, writer_locks, &self.old)?;
            }
            merge_signing_records(&self.old, &staged, leases)?;
        }
        if occupied(dst)? {
            return Err(format!(
                "destination appeared during restore: {}",
                dst.display()
            ));
        }
        fs::rename(&staged, &*dst)
            .map_err(|err| format!("failed to publish restored store '{name}': {err}"))?;
        neo_primitives::durable_fs::sync_parent_directory(dst)
            .map_err(|err| format!("failed to sync published store '{name}': {err}"))?;
        self.published = Some(directory(dst)?);
        Ok(())
    }

    fn rollback(&mut self) -> Result<(), String> {
        let dst = &self.target.dst;
        if let Some(published) = self.published.take() {
            if directory(dst)? != published {
                return Err(format!(
                    "{} changed after publication, check {}",
                    dst.display(),
                    self.old.display()
                ));
            }
            drop(published);
            fs::rename(dst, self.scratch.path().join("store")).map_err(|err| {
                format!(
                    "cannot withdraw {}: {err} (original location {})",
                    dst.display(),
                    self.old.display()
                )
            })?;
        }
        self.target.leases.clear();
        self.target.writer_locks.clear();
        if self.moved {
            if occupied(dst)? {
                return Err(format!(
                    "{} occupied, original remains at {}",
                    dst.display(),
                    self.old.display()
                ));
            }
            fs::rename(&self.old, dst).map_err(|err| {
                format!(
                    "cannot move original {} back to {}: {err}",
                    self.old.display(),
                    dst.display()
                )
            })?;
        }
        Ok(())
    }
}

/// Verify and restore all stores. Keep each replaced directory under its
/// pre-restore name and carry local signing watermarks forward.
pub(crate) fn restore_backup(
    backup_dir: &Path,
    to: Option<&Path>,
    dry_run: bool,
) -> Result<usize, String> {
    let source = fs::canonicalize(absolute_target(backup_dir)?)
        .map_err(|err| format!("cannot open backup {}: {err}", backup_dir.display()))?;
    let verified = verify_backup(&source)?;
    let mut plan = targets(&source, to)?;
    if dry_run {
        for target in &plan {
            info!(target: "neo", store=%target.name, from=%target.src.display(),to=%target.dst.display(),
                nested=?target.nested,"restore dry-run plan");
        }
        return Ok(verified);
    }
    for target in &mut plan {
        acquire_target_writer_locks(
            &target.name,
            &target.nested,
            &mut target.writer_locks,
            &target.dst,
        )?;
    }

    let stamp = unix_secs();
    let mut staged = plan
        .into_iter()
        .map(|target| Staged::new(target, stamp))
        .collect::<Result<Vec<_>, _>>()?;
    for item in &staged {
        if staged
            .iter()
            .any(|other| overlaps(&item.old, &other.target.dst))
            || overlaps(&item.old, &source)
        {
            return Err(format!(
                "restore would overlap saved directory {}",
                item.old.display()
            ));
        }
    }
    for i in 0..staged.len() {
        if let Err(mut err) = staged[i].publish() {
            for item in staged[..=i].iter_mut().rev() {
                if let Err(reason) = item.rollback() {
                    err.push_str(&format!(
                        ". Rollback failed: {reason}. Keep the node stopped"
                    ));
                }
            }
            return Err(err);
        }
    }
    Ok(verified)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_leaves_an_unexpected_replacement_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("snapshot");
        let dst = dir.path().join("current");
        for p in [&src, &dst] {
            fs::create_dir(p).unwrap();
        }
        fs::write(src.join("value"), "snapshot").unwrap();
        fs::write(dst.join("value"), "original").unwrap();
        let target = Target {
            name: "main".into(),
            src,
            dst: dst.clone(),
            nested: BTreeMap::new(),
            leases: Vec::new(),
            writer_locks: Vec::new(),
        };
        let mut stage = Staged::new(target, 7).unwrap();
        stage.publish().unwrap();
        // An open directory handle can also prevent the external move.
        match fs::rename(&dst, dir.path().join("published")) {
            Ok(()) => {}
            #[cfg(windows)]
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                stage.rollback().unwrap();
                assert_eq!(fs::read(dst.join("value")).unwrap(), b"original");
                return;
            }
            Err(e) => panic!("{e}"),
        }
        fs::create_dir(&dst).unwrap();
        fs::write(dst.join("value"), "unrelated").unwrap();
        let err = stage.rollback().unwrap_err();
        assert!(err.contains("changed"), "{err}");
        assert_eq!(fs::read(dst.join("value")).unwrap(), b"unrelated");
        assert_eq!(fs::read(stage.old.join("value")).unwrap(), b"original");
    }

    #[test]
    fn restore_rejects_active_writer_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let backup = tmp.path().join("backup");
        let store_src = backup.join("store");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(&store_src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(store_src.join("mdbx.dat"), b"db").unwrap();
        let digest = sha256_file_hex(&store_src.join("mdbx.dat")).unwrap();
        write_manifest(
            &backup.join(BACKUP_MANIFEST),
            &[
                ("format".to_string(), MANIFEST_FORMAT.to_string()),
                ("stores".to_string(), "store".to_string()),
                (
                    "store.store".to_string(),
                    dst.to_string_lossy().into_owned(),
                ),
                ("sha256.store/mdbx.dat".to_string(), digest),
            ],
        )
        .unwrap();
        let held = acquire_writer_lock(&dst, "ledger").unwrap();
        let err = restore_backup(&backup, None, false).unwrap_err();
        assert!(err.contains("already in use"), "{err}");
        drop(held);
        assert_eq!(restore_backup(&backup, None, false).unwrap(), 1);
    }
}
