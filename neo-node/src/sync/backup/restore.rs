//! Offline restore. Stage every copy before moving any live directory. If a
//! later handoff fails, reverse all earlier handoffs in the opposite order.
//! The operator must stop writers throughout, including during rollback.
use super::*;
use std::io::ErrorKind;
use tempfile::TempDir;

const RECOVERY: &str = "ConsensusState";

struct Target {
    name: String,
    src: PathBuf,
    dst: PathBuf,
    recovery: Option<PathBuf>,
    leases: Vec<(OsString, JournalLease)>,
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
fn destination(path: &Path) -> Result<PathBuf, String> {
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

fn overlaps(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    let (a, b) = (
        PathBuf::from(a.to_string_lossy().to_lowercase()),
        PathBuf::from(b.to_string_lossy().to_lowercase()),
    );
    #[cfg(windows)]
    let (a, b) = (a.as_path(), b.as_path());
    a.starts_with(b) || b.starts_with(a)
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
            recovery: None,
            leases: Vec::new(),
        });
    }

    // The named validator roles use one nested recovery DB. Publish both
    // snapshots as a single tree, irrespective of the manifest's store order.
    // Explicit --to always produces independent store directories.
    if to.is_none()
        && let Some(primary) = fields.get("primary_store").filter(|p| !p.is_empty())
    {
        let parent = plan
            .iter()
            .find(|s| s.name == *primary)
            .ok_or_else(|| format!("unknown primary store '{primary}'"))?;
        let recovery = parent.dst.join(RECOVERY);
        if let Some(index) = plan.iter().position(|s| s.dst == recovery) {
            if occupied(&parent.src.join(RECOVERY))? {
                return Err(format!("primary snapshot already contains {RECOVERY}"));
            }
            let child = plan.remove(index);
            let parent = plan
                .iter_mut()
                .find(|s| s.name == *primary)
                .expect("primary still present");
            check_signing_records(&child.src, StoreKind::RecoverySnapshot, &mut parent.leases)?;
            parent.recovery = Some(child.src);
        }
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
            recovery,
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
        if let Some(recovery) = recovery {
            copy_dir_recursive(recovery, &staged.join(RECOVERY))
                .map_err(|err| format!("failed to stage {RECOVERY}: {err}"))?;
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
            dst, leases, name, ..
        } = &mut self.target;
        let staged = self.scratch.path().join("store");
        if occupied(dst)? {
            if occupied(&self.old)? {
                return Err(format!(
                    "previous restore directory already exists: {}",
                    self.old.display()
                ));
            }
            // Windows will not rename a directory containing an open lease.
            // Reacquire the original journal immediately after its move.
            #[cfg(windows)]
            leases.clear();
            fs::rename(&*dst, &self.old).map_err(|err| {
                format!(
                    "failed to move {} to {}: {err}",
                    dst.display(),
                    self.old.display()
                )
            })?;
            self.moved = true;
            #[cfg(windows)]
            check_signing_records(&self.old, StoreKind::Local, leases)?;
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
    let plan = targets(&source, to)?;
    if dry_run {
        for target in &plan {
            info!(target: "neo", store=%target.name, from=%target.src.display(),to=%target.dst.display(),
                recovery=?target.recovery,"restore dry-run plan");
        }
        return Ok(verified);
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
            recovery: None,
            leases: Vec::new(),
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
}
