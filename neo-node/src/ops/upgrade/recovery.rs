//! Keep rollback independent of the free space needed for a second full
//! copy of the previous program. The durable backup remains a separate file.

use super::{
    MAX_BINARY_BYTES, MAX_METADATA_BYTES, UPGRADE_STATE_FILE, UpgradeState, publish_binary,
    replace_checked, sha256_file_hex, stage_binary,
};
use anyhow::{Context, Result, bail};
use neo_primitives::durable_fs::{replace_file_durable, write_file_durable};
use std::path::{Path, PathBuf};
use tempfile::{TempDir, TempPath};

/// Private to one swap, on the installation volume even for a remote upgrade
/// directory. Never link a staged candidate or the durable backup to the live file.
#[derive(Debug)]
pub(in crate::ops) struct RecoveryImage {
    _directory: TempDir,
    path: PathBuf,
}

impl RecoveryImage {
    pub(super) fn retain(target: &Path) -> Result<Self> {
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut builder = tempfile::Builder::new();
        builder.prefix(".neo-recovery-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir_in(parent)?;
        let path = directory.path().join("image");
        // A Unix supervisor keeps its original executable mapped even when
        // replaced. Retain that inode. On Windows moving a mapped executable
        // can fail, so prepare a separate copy before committing the swap.
        if !link_current(target, &path)? {
            replace_checked(target, &path, None, None).context("prepare local rollback image")?;
        }
        Ok(Self {
            _directory: directory,
            path,
        })
    }

    fn matches(&self, digest: &str) -> bool {
        self.path
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file())
            && sha256_file_hex(&self.path, MAX_BINARY_BYTES)
                .is_ok_and(|actual| actual.eq_ignore_ascii_case(digest))
    }
}

#[cfg(unix)]
fn link_current(target: &Path, image: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let meta = target.symlink_metadata()?;
    // Only preserve a private, ordinary executable. Copy for symlinks,
    // special mode bits, external aliases or filesystems without hard links.
    Ok(meta.is_file()
        && meta.nlink() == 1
        && meta.mode() & 0o7122 == 0o100
        && std::fs::hard_link(target, image).is_ok())
}

#[cfg(not(unix))]
fn link_current(_target: &Path, _image: &Path) -> Result<bool> {
    Ok(false)
}

#[derive(Clone, Copy)]
pub(super) enum Change<'a> {
    Install(Option<&'a RecoveryImage>),
    Rollback(Option<&'a RecoveryImage>),
}

/// Prepare both files and an undo path before publishing either. The caller
/// holds the upgrade lock and has already checked the durable rollback digest.
pub(super) fn install_and_record(
    upgrade_dir: &Path,
    state: &UpgradeState,
    source: &Path,
    target: &Path,
    change: Change<'_>,
) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(state)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_METADATA_BYTES {
        bail!("upgrade state exceeds {MAX_METADATA_BYTES} bytes");
    }
    let pending = upgrade_dir.join(format!("{UPGRADE_STATE_FILE}.tmp"));
    write_file_durable(&pending, &bytes).context("prepare upgrade state")?;
    let pending = TempPath::from_path(pending);

    let staged;
    let image = match change {
        Change::Rollback(Some(saved))
            if state
                .active_sha256
                .as_deref()
                .is_some_and(|sha| saved.matches(sha)) =>
        {
            saved.path.as_path()
        }
        _ => {
            staged = stage_binary(source, target, state.active_sha256.as_deref())?;
            staged.as_ref()
        }
    };

    // Never spend a backup slot if the metadata or candidate could not be
    // prepared. On rollback keep an undo image of the outgoing candidate.
    let undo;
    let restore = match change {
        Change::Install(_) => {
            if let Some(backup) = &state.previous_binary {
                replace_checked(target, backup, state.previous_sha256.as_deref(), None)
                    .context("back up active binary")?;
            }
            state.previous_binary.as_deref()
        }
        Change::Rollback(_) if target.is_file() => {
            undo = RecoveryImage::retain(target).context("save current binary before rollback")?;
            Some(undo.path.as_path())
        }
        Change::Rollback(_) => None,
    };

    let restore_prior = || -> Result<()> {
        let Some(prior) = restore else {
            return std::fs::remove_file(target).context("undo first install");
        };
        match change {
            Change::Rollback(_) => publish_binary(prior, target, Some(upgrade_dir)),
            Change::Install(Some(saved))
                if state
                    .previous_sha256
                    .as_deref()
                    .is_some_and(|sha| saved.matches(sha)) =>
            {
                publish_binary(&saved.path, target, Some(upgrade_dir))
            }
            Change::Install(_) => replace_checked(
                prior,
                target,
                state.previous_sha256.as_deref(),
                Some(upgrade_dir),
            ),
        }
    };
    // This path was allocated by the current installation under the lock.
    // Never delete it on an ambiguous error or when restoring a rollback.
    let discard_unused_backup = || {
        if matches!(change, Change::Install(_))
            && let (Some(path), Some(previous)) = (restore, state.previous_sha256.as_deref())
            && sha256_file_hex(target, MAX_BINARY_BYTES).is_ok_and(|s| s == previous)
            && let Err(error) = std::fs::remove_file(path)
        {
            tracing::warn!(target:"neo::upgrade", %error, "could not remove unused upgrade backup");
        }
    };

    if let Err(error) = publish_binary(image, target, Some(upgrade_dir)) {
        // A directory sync can fail after a successful rename. If the
        // prepared image was consumed, revert it before abandoning the state.
        if !image.try_exists()?
            && let Some(next) = state.active_sha256.as_deref()
            && sha256_file_hex(target, MAX_BINARY_BYTES).is_ok_and(|s| s.eq_ignore_ascii_case(next))
        {
            restore_prior()
                .with_context(|| format!("restore binary after install error: {error}"))?;
        }
        discard_unused_backup();
        return Err(error);
    }
    if let Err(error) = replace_file_durable(&pending, &upgrade_dir.join(UPGRADE_STATE_FILE)) {
        // If the metadata was renamed but fsync failed, both files already agree.
        if pending.try_exists()? {
            restore_prior()
                .with_context(|| format!("restore binary after upgrade state error: {error}"))?;
            discard_unused_backup();
        }
        return Err(error).context("publish upgrade state");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::upgrade::{
        UpgradePlan, apply_triggered_plan, read_upgrade_state, rollback_canary, write_upgrade_plan,
    };
    use std::fs;

    fn hash(file: &Path) -> Result<String> {
        sha256_file_hex(file, MAX_BINARY_BYTES)
    }

    fn upgrade(root: &Path, target: &Path) -> Result<(UpgradePlan, RecoveryImage)> {
        fs::write(target, b"old")?;
        let binary_path = root.join("candidate");
        fs::write(&binary_path, b"next")?;
        let plan = UpgradePlan {
            target_version: "v1.4.0".to_owned(),
            sha256: hash(&binary_path)?,
            binary_path,
            apply_at_height: None,
            staged_at_ms: 73,
            trigger_pid: Some(15),
            source: "local".to_owned(),
        };
        write_upgrade_plan(root, &plan)?;
        Ok(apply_triggered_plan(root, 15, target, None)?.unwrap())
    }

    #[test]
    fn missing_or_changed_recovery_image_falls_back_to_verified_backup() -> Result<()> {
        for missing in [true, false] {
            let root = tempfile::tempdir()?;
            let target = root.path().join("node");
            let (plan, image) = upgrade(root.path(), &target)?;
            if missing {
                fs::remove_file(&image.path)?;
            } else {
                fs::write(&image.path, b"unrelated")?;
            }
            let state =
                rollback_canary(root.path(), &target, "startup", &plan.sha256, Some(&image))?;
            assert_eq!(fs::read(&target)?, b"old");
            assert_eq!(fs::read(state.previous_binary.unwrap())?, b"old");
            let saved = image.path.clone();
            drop(image);
            assert!(!saved.parent().unwrap().try_exists()?);
        }
        Ok(())
    }

    #[test]
    fn local_image_cannot_override_a_corrupt_durable_backup() -> Result<()> {
        let root = tempfile::tempdir()?;
        let target = root.path().join("node");
        let (plan, image) = upgrade(root.path(), &target)?;
        let before = read_upgrade_state(root.path())?;
        fs::write(before.previous_binary.as_ref().unwrap(), b"changed")?;
        assert!(
            rollback_canary(root.path(), &target, "startup", &plan.sha256, Some(&image)).is_err()
        );
        assert_eq!(read_upgrade_state(root.path())?, before);
        assert_eq!(fs::read(&target)?, b"next");
        assert_eq!(fs::read(&image.path)?, b"old");
        Ok(())
    }

    #[test]
    fn failed_state_publication_undoes_only_the_current_install() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let target = root.join("node");
        fs::write(&target, b"old")?;
        let source = root.join("candidate");
        fs::write(&source, b"next")?;
        let backup = root.join("new-backup");
        let state = UpgradeState {
            active_sha256: Some(hash(&source)?),
            previous_binary: Some(backup.clone()),
            previous_sha256: Some(hash(&target)?),
            ..Default::default()
        };
        // Pretend the final metadata destination became unusable after
        // reading the old state. Preparation and binary publication succeed.
        fs::create_dir(root.join(UPGRADE_STATE_FILE))?;
        let result = install_and_record(root, &state, &source, &target, Change::Install(None));
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("publish upgrade state")
        );
        assert_eq!(fs::read(&target)?, b"old");
        assert!(!root.join("upgrade-state.json.tmp").try_exists()?);
        assert!(!backup.try_exists()?);
        Ok(())
    }

    #[test]
    fn failed_rollback_publication_restores_candidate_and_keeps_backup() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let target = root.join("node");
        let (_, image) = upgrade(root, &target)?;
        let mut state = read_upgrade_state(root)?;
        state.active_sha256.clone_from(&state.previous_sha256);
        let backup = state.previous_binary.as_ref().unwrap();
        fs::rename(root.join(UPGRADE_STATE_FILE), root.join("original-state"))?;
        fs::create_dir(root.join(UPGRADE_STATE_FILE))?;
        let result = install_and_record(
            root,
            &state,
            backup,
            &target,
            Change::Rollback(Some(&image)),
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("publish upgrade state")
        );
        assert_eq!(fs::read(&target)?, b"next");
        assert_eq!(fs::read(backup)?, b"old");
        assert!(!root.join("upgrade-state.json.tmp").try_exists()?);
        Ok(())
    }
}
