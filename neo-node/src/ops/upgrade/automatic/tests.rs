//! The release service is deliberately absent. Exercise the same candidate
//! publication, lock, apply and rollback operations as a real supervisor.
use super::super::{
    FetchError, apply_triggered_plan, apply_verified_plan, clear_upgrade_plan, replace_checked,
    retry_after, rollback_canary, rollback_to_previous, write_upgrade_plan,
};
use super::*;
use reqwest::{StatusCode, header::HeaderMap};
use serde_json::json;
use std::fs;

fn release(tag: &str) -> release::Release {
    serde_json::from_value(json!({
        "tag_name":tag, "html_url":format!("https://github.com/{DEFAULT_UPGRADE_REPO}/releases/tag/{tag}"),
        "draft":false, "prerelease":false, "assets":[]
    })).unwrap()
}

fn next_release() -> release::Release {
    let v = Version::parse(CURRENT).unwrap();
    release(&format!("v{}.{}.{}", v.major, v.minor, v.patch + 1))
}

#[test]
fn decide_by_stable_semver_and_repository() -> Result<()> {
    let state = UpgradeState::default();
    for (active, tag, skip) in [
        ("1.2.3", "v1.2.2", Some(Outcome::Current)),
        ("1.2.3", "v1.2.3+build", Some(Outcome::Current)),
        ("1.2.3", "2.0.0", Some(Outcome::ManualUpgradeRequired)),
        ("0.2.3", "v0.3.0", Some(Outcome::ManualUpgradeRequired)),
        ("0.2.3", "v0.2.4", None),
        ("1.2.3", "V1.2.4", None),
        ("1.2.3", "v1.10.0", None),
        ("1.2.3-rc.1", "v1.2.3", None),
    ] {
        assert_eq!(eligible(&release(tag), active, &state)?, skip, "{tag}");
    }
    for bad in ["v1.3.0-alpha", " v1.2.4", "../archive", "nightly", "1.2"] {
        assert!(eligible(&release(bad), "1.2.3", &state).is_err());
    }
    let mut other = next_release();
    other.draft = true;
    assert!(eligible(&other, CURRENT, &state).is_err());
    other.draft = false;
    other.prerelease = true;
    assert!(eligible(&other, CURRENT, &state).is_err());
    other.prerelease = false;
    other.html_url.push_str("/extra");
    assert!(eligible(&other, CURRENT, &state).is_err());
    Ok(())
}

#[test]
fn a_recorded_rollback_suppresses_that_release_including_legacy_local_versions() -> Result<()> {
    for rollback in ["v1.4.0", "neo-node 1.4.0", "1.4.0+local"] {
        let state = UpgradeState {
            last_rollback_from_version: Some(rollback.into()),
            ..Default::default()
        };
        for tag in ["v1.3.7", "v1.4.0"] {
            assert_eq!(
                eligible(&release(tag), "1.3.6", &state)?,
                Some(Outcome::RolledBack)
            );
        }
        assert_eq!(eligible(&release("v1.4.1"), "1.3.6", &state)?, None);
    }
    Ok(())
}

#[test]
fn reset_and_retry_headers_are_lower_bounds_with_backoff() {
    let mut headers = HeaderMap::new();
    assert_eq!(retry_after(&headers, 60), 0);
    headers.insert("x-ratelimit-reset", "3660".parse().unwrap());
    assert_eq!(retry_after(&headers, 60), 0);
    headers.insert("x-ratelimit-remaining", "0".parse().unwrap());
    assert_eq!(retry_after(&headers, 60), 3601);
    headers.insert("retry-after", "1800".parse().unwrap());
    assert_eq!(retry_after(&headers, 60), 3601);
    assert_eq!(retry_after(&headers, 3700), 1800);
    headers.insert("retry-after", "invalid".parse().unwrap());
    let error = anyhow::Error::new(FetchError {
        status: StatusCode::FORBIDDEN,
        retry_after: retry_after(&headers, 60),
    })
    .context("release metadata");
    assert_eq!(
        retry(&error, 0),
        (Outcome::RateLimited, Duration::from_secs(3601))
    );
    let failure = anyhow::anyhow!("unavailable");
    assert_eq!(retry(&failure, 0), (Outcome::Failed, RETRY));
    assert_eq!(retry(&failure, 1), (Outcome::Failed, RETRY * 2));
    assert_eq!(retry(&failure, u32::MAX), (Outcome::Failed, INTERVAL));
}

const PID: u32 = 77;

fn candidate(target: &Path, work: &Path) -> Result<Candidate> {
    let binary_path = work.join(format!("neo-node{}", std::env::consts::EXE_SUFFIX));
    fs::write(target, b"active")?;
    fs::write(&binary_path, b"next")?;
    Ok(Candidate {
        plan: UpgradePlan {
            target_version: next_release().tag_name,
            sha256: sha256_file_hex(&binary_path, MAX_BINARY_BYTES)?,
            binary_path,
            apply_at_height: None,
            staged_at_ms: 123,
            trigger_pid: Some(PID),
            source: "test".into(),
        },
        previous_sha256: sha256_file_hex(target, MAX_BINARY_BYTES)?,
    })
}

#[test]
fn manual_plan_wins_before_fetch_before_publication_and_during_shutdown() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let work = handoff(root)?;
    let work = work.path();
    let target = root.join("live");
    let pending = candidate(&target, work)?;
    let manual = UpgradePlan {
        binary_path: root.join("manual"),
        apply_at_height: Some(u32::MAX),
        trigger_pid: None,
        ..pending.plan.clone()
    };
    write_upgrade_plan(root, &manual)?;
    // The initial check must not need a runtime or make a request.
    let skip = futures::executor::block_on(check(root, work, &mut None))?;
    assert_eq!(skip, Outcome::ManualPlan);
    assert_eq!(
        pending.publish(root, work, &next_release())?,
        Outcome::ManualPlan
    );
    assert!(!work.join(HANDOFF).exists());
    clear_upgrade_plan(root);
    assert_eq!(
        candidate(&target, work)?.publish(root, work, &next_release())?,
        Outcome::Staged
    );
    write_upgrade_plan(root, &manual)?;
    assert!(apply_triggered_plan(root, PID, &target, Some(work))?.is_none());
    assert_eq!(read_upgrade_plan(root)?, Some(manual));
    assert_eq!(fs::read(&target)?, b"active");
    Ok(())
}

#[test]
fn handoff_is_per_child_and_checks_both_files_again_after_drain() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let other = handoff(root)?;
    let target = root.join("live");
    let apply = |pid, work| apply_triggered_plan(root, pid, &target, Some(work));
    let path;
    {
        let work = handoff(root)?;
        path = work.path().to_owned();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata()?.permissions().mode() & 0o077, 0);
        }
        let pending = candidate(&target, &path)?;
        let binary = pending.plan.binary_path.clone();
        let sha256 = pending.plan.sha256.clone();
        assert_eq!(
            pending.publish(root, &path, &next_release())?,
            Outcome::Staged
        );
        assert!(apply(PID, other.path())?.is_none());
        assert!(apply(PID + 1, &path).is_err());
        fs::write(&target, b"changed locally")?;
        assert!(apply(PID, &path).is_err());
        assert_eq!(fs::read(&target)?, b"changed locally");
        fs::write(&target, b"active")?;
        fs::write(&binary, b"changed candidate")?;
        assert!(apply(PID, &path).is_err());
        assert!(replace_checked(&binary, &target, Some(&sha256), Some(root)).is_err());
        assert_eq!(fs::read(&target)?, b"active");
        assert_eq!(read_upgrade_state(root)?, UpgradeState::default());
    }
    assert!(!path.exists());
    assert!(read_upgrade_plan(root)?.is_none());
    Ok(())
}

#[test]
fn failed_upgrades_do_not_consume_backup_slots() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let target = root.join("live");
    let candidate = candidate(&target, root)?.plan;
    write_upgrade_plan(root, &candidate)?;
    let backups = root.join("backups");
    fs::create_dir(&backups)?;
    let preserved = backups.join(format!("neo-node-prev-1{}", std::env::consts::EXE_SUFFIX));
    fs::write(&preserved, b"history")?;
    // The state cannot be prepared. Repeating an install must not allocate
    // a full extra copy on each attempt, or prune earlier restores.
    fs::create_dir(root.join("upgrade-state.json.tmp"))?;
    for _ in 0..2 {
        assert!(apply_verified_plan(root, &candidate, &target).is_err());
        assert_eq!(fs::read(&target)?, b"active");
        assert_eq!(read_upgrade_plan(root)?.as_ref(), Some(&candidate));
        assert_eq!(fs::read(&preserved)?, b"history");
    }
    assert_eq!(fs::read_dir(backups)?.count(), 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn canary_reuses_the_original_inode_without_aliasing_the_backup() -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let target = root.join("live");
    let work = handoff(root)?;
    let plan = candidate(&target, work.path())?.plan;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700))?;
    // Keep the original open like a running supervisor. Its blocks cannot
    // be freed by replacing the directory entry.
    let running = fs::File::open(&target)?;
    let original = running.metadata()?;
    let probe = root.join("probe");
    if fs::hard_link(&target, &probe).is_err() {
        return Ok(());
    }
    fs::remove_file(probe)?;
    write_upgrade_plan(root, &plan)?;
    let (applied, previous) = apply_triggered_plan(root, PID, &target, None)?.unwrap();
    assert_eq!(fs::read(&target)?, b"next");
    let rolled = rollback_canary(
        root,
        &target,
        "failed to boot",
        &applied.sha256,
        Some(&previous),
    )?;
    let backup = rolled.previous_binary.unwrap();
    assert_eq!(fs::read(&target)?, b"active");
    let restored = fs::metadata(&target)?;
    assert_eq!(restored.ino(), original.ino());
    assert_eq!(restored.permissions().mode(), original.permissions().mode());
    assert_ne!(fs::metadata(&backup)?.ino(), restored.ino());
    fs::write(&target, b"changed")?;
    assert_eq!(fs::read(&backup)?, b"active");
    Ok(())
}

#[test]
fn apply_canary_rollback_and_manual_restage_preserve_the_last_good_binary() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let work = handoff(root)?;
    let work = work.path();
    let target = root.join("live");
    let pending = candidate(&target, work)?;
    let plan = pending.plan.clone();
    pending.publish(root, work, &next_release())?;
    let (applied_plan, previous) = apply_triggered_plan(root, PID, &target, Some(work))?.unwrap();
    assert_eq!(applied_plan, plan);
    assert_eq!(fs::read(&target)?, b"next");
    let applied = read_upgrade_state(root)?;
    assert_eq!(
        applied.active_version.as_deref(),
        Some(plan.target_version.as_str())
    );

    let mut manual = UpgradePlan {
        trigger_pid: None,
        ..plan.clone()
    };
    write_upgrade_plan(root, &manual)?;
    assert!(apply_verified_plan(root, &manual, &target).is_err());
    assert_eq!(read_upgrade_state(root)?, applied);

    manual.apply_at_height = Some(u32::MAX);
    manual.binary_path = root.join("another");
    write_upgrade_plan(root, &manual)?;
    assert!(rollback_canary(root, &target, "old canary", "other", Some(&previous)).is_err());
    assert_eq!(fs::read(&target)?, b"next");
    fs::write(&target, b"another install")?;
    assert!(
        rollback_canary(
            root,
            &target,
            "another install",
            &plan.sha256,
            Some(&previous)
        )
        .is_err()
    );
    assert_eq!(fs::read(&target)?, b"another install");
    fs::write(&target, b"next")?;
    let rolled = rollback_canary(
        root,
        &target,
        "failed to boot",
        &plan.sha256,
        Some(&previous),
    )?;
    assert_eq!(fs::read(&target)?, b"active");
    assert_eq!(read_upgrade_plan(root)?.as_ref(), Some(&manual));
    // Repeating the rollback must not overwrite the original failure or
    // clear a later maintenance plan. A missing installation is recoverable.
    assert!(rollback_to_previous(root, &target, "already restored").is_err());
    assert_eq!(read_upgrade_plan(root)?.as_ref(), Some(&manual));
    assert_eq!(read_upgrade_state(root)?, rolled);
    assert_eq!(
        eligible(&next_release(), CURRENT, &rolled)?,
        Some(Outcome::RolledBack)
    );
    fs::remove_file(&target)?;
    rollback_to_previous(root, &target, "restore missing executable")?;
    assert_eq!(fs::read(&target)?, b"active");
    assert!(read_upgrade_plan(root)?.is_none());
    Ok(())
}
