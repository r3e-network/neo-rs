//! One supervised child can report a terminal dBFT worker failure. No address
//! or PID supplied by the child is ever used to signal another process.

use super::CRASH_LOOP_WINDOW;
use neo_primitives::durable_fs::ExclusiveFileLock;
use std::ffi::OsStr;
use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;
use std::time::Instant;
use tokio::process::Command;

const GUARD_ENV: &str = "NEO_SUPERVISOR_CONSENSUS_GUARD";
const UNRESPONSIVE: i32 = 70;
const MAX_RESTARTS: usize = 3;

/// A unique directory per spawn, with a live lease for this child only.
/// Drop the handle before removing the directory (also on Windows).
pub(super) struct Grant {
    lock: Option<(u32, ExclusiveFileLock)>,
    directory: tempfile::TempDir,
}

impl Grant {
    pub(super) fn prepare(cmd: &mut Command) -> io::Result<Self> {
        cmd.env_remove(GUARD_ENV);
        let mut builder = tempfile::Builder::new();
        builder.prefix("neo-consensus-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir()?;
        cmd.env(GUARD_ENV, directory.path());
        Ok(Self {
            lock: None,
            directory,
        })
    }

    pub(super) fn bind(&mut self, pid: u32) -> io::Result<()> {
        let lock = File::create_new(self.directory.path().join(format!("{pid}.live")))?;
        let lock = ExclusiveFileLock::try_acquire(lock).map_err(io::Error::other)?;
        self.lock = Some((pid, lock));
        Ok(())
    }

    pub(super) fn reported(&self, code: Option<i32>) -> bool {
        code == Some(UNRESPONSIVE)
            && self.lock.as_ref().is_some_and(|(pid, _)| {
                self.directory
                    .path()
                    .join(format!("{pid}.reported"))
                    .is_file()
            })
    }
}

fn claim(supervised: Option<&OsStr>, directory: Option<&Path>) -> bool {
    let Some(dir) = directory.filter(|_| supervised == Some(OsStr::new("1"))) else {
        return false;
    };
    let pid = std::process::id();
    let Ok(lease) = File::open(dir.join(format!("{pid}.live"))) else {
        return false;
    };
    // A stale directory from a dead supervisor cannot authorize an exit.
    matches!(lease.try_lock_shared(), Err(TryLockError::WouldBlock))
        && File::create_new(dir.join(format!("{pid}.reported"))).is_ok()
}

/// The controller must have authorized recovery, cancelled its unresponsive
/// worker and waited for it to finish. Never unwind through a stuck runtime.
/// The supervisor reaps this process before starting another validator.
pub(crate) fn exit_unresponsive_consensus() -> bool {
    if !claim(
        std::env::var_os(super::SUPERVISED_CHILD_ENV).as_deref(),
        std::env::var_os(GUARD_ENV).as_deref().map(Path::new),
    ) {
        return false;
    }
    std::process::exit(UNRESPONSIVE);
}

/// Elapsed uptime does not prove the validator recovered. Keep this budget
/// through ordinary crashes, planned replacements and canary rollbacks.
#[derive(Default)]
pub(super) struct Restarts(Vec<Instant>);

impl Restarts {
    pub(super) fn allow(&mut self, now: Instant) -> bool {
        self.0
            .retain(|t| now.saturating_duration_since(*t) < CRASH_LOOP_WINDOW);
        if self.0.len() >= MAX_RESTARTS {
            return false;
        }
        self.0.push(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::supervisor::{self, ChildExitAction, Stop};
    use std::process::Stdio;
    use std::time::Duration;

    #[tokio::test]
    async fn supervised_worker_exit_is_revoked_before_forwarding_service_eof() {
        const PROBE: &str = "NEO_TEST_SUPERVISED_WORKER_EXIT";
        if std::env::var_os(PROBE).is_some() {
            // The test runner itself acts as a child, with no node or network.
            io::copy(&mut io::stdin(), &mut io::sink()).unwrap();
            assert!(!exit_unresponsive_consensus());
            return;
        }
        for requested_stop in [false, true] {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.arg("supervised_worker_exit_is_revoked_before_forwarding_service_eof")
                .env(PROBE, "1")
                .env(supervisor::SUPERVISED_CHILD_ENV, "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .kill_on_drop(true);
            let mut grant = Some(Grant::prepare(&mut cmd).unwrap());
            let mut child = cmd.spawn().unwrap();
            let mut lifetime = child.stdin.take();
            grant.as_mut().unwrap().bind(child.id().unwrap()).unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(25), child.wait())
                    .await
                    .is_err()
            );
            if requested_stop {
                supervisor::forward_graceful_stop_to_child(
                    &child,
                    Stop::Eof,
                    &mut grant,
                    &mut lifetime,
                );
                assert!(lifetime.is_none() && grant.is_none());
            } else {
                // Let the probe attempt emergency exit while still authorized.
                drop(lifetime.take());
            }
            let status = tokio::time::timeout(Duration::from_secs(15), child.wait())
                .await
                .unwrap()
                .unwrap();
            if requested_stop {
                assert!(status.success());
            } else {
                assert_eq!(status.code(), Some(UNRESPONSIVE));
                assert!(grant.unwrap().reported(status.code()));
                assert_eq!(
                    supervisor::classify_child_exit(status.code()),
                    ChildExitAction::Restart
                );
            }
        }
    }

    #[test]
    fn hung_worker_requires_a_live_grant_for_this_process_and_reports_only_once() {
        let mut cmd = Command::new("unused");
        let mut grant = Grant::prepare(&mut cmd).unwrap();
        let dir = grant.directory.path().to_owned();
        let supervised = Some(OsStr::new("1"));
        let pid = std::process::id();
        assert!(!claim(supervised, None));
        assert!(!claim(supervised, Some(&dir)));
        grant.bind(pid).unwrap();
        assert!(!claim(None, Some(&dir)));
        assert!(!claim(Some(OsStr::new("0")), Some(&dir)));
        assert!(!grant.reported(Some(UNRESPONSIVE)));
        assert!(claim(supervised, Some(&dir)));
        assert!(!claim(supervised, Some(&dir)));
        assert!(grant.reported(Some(UNRESPONSIVE)));
        assert!(!grant.reported(Some(75)));
        assert!(!grant.reported(None));
        drop(grant);
        assert!(!dir.exists());
    }

    #[test]
    fn wrong_child_and_orphaned_markers_do_not_authorize_an_exit() {
        let mut cmd = Command::new("unused");
        let mut grant = Grant::prepare(&mut cmd).unwrap();
        let supervised = Some(OsStr::new("1"));
        let pid = std::process::id();
        grant.bind(pid.wrapping_add(1)).unwrap();
        assert!(!claim(supervised, Some(grant.directory.path())));
        grant.bind(pid).unwrap();
        drop(grant.lock.take());
        assert!(!claim(supervised, Some(grant.directory.path())));
    }

    #[test]
    fn hung_worker_budget_is_rolling_even_after_two_minutes_of_uptime() {
        let mut history = Restarts::default();
        let base = Instant::now();
        let allow = |history: &mut Restarts, secs| history.allow(base + Duration::from_secs(secs));
        for t in [0, 160, 320] {
            assert!(allow(&mut history, t));
        }
        assert!(!allow(&mut history, 899));
        assert!(allow(&mut history, 900));
        assert!(!allow(&mut history, 1059));
        assert!(allow(&mut history, 1060));
    }
}
