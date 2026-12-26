//! Self-supervising daemon watchdog (`--supervise`).
//!
//! Spawns the current `neo-node` executable as a monitored child process,
//! forwarding termination signals and automatically respawning after crashes
//! with exponential backoff, healthy-uptime streak resets, crash-recovery
//! environment markers, and a bounded crash-loop circuit breaker.

use anyhow::{Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// Environment variable set on the supervised child process to prevent recursion.
pub(crate) const SUPERVISED_CHILD_ENV: &str = "NEO_SUPERVISED_CHILD";
/// Environment variable instructing the respawned child to reconcile after a crash.
pub(crate) const RECOVER_AFTER_CRASH_ENV: &str = "NEO_RECOVER_AFTER_CRASH";
/// Environment variable reporting consecutive crash restarts in the current window.
pub(crate) const CRASH_RESTART_COUNT_ENV: &str = "NEO_CRASH_RESTART_COUNT";
/// Optional environment override for post-upgrade canary probation seconds (default 120s).
pub(crate) const UPGRADE_CANARY_SECS_ENV: &str = "NEO_UPGRADE_CANARY_SECS";

/// Default maximum consecutive crash restarts allowed before circuit-breaking.
pub(crate) const DEFAULT_MAX_CRASH_RESTARTS: u32 = 10;
/// Uptime after which the consecutive crash streak resets to zero (also default canary probation).
pub(crate) const HEALTHY_UPTIME_RESET: Duration = Duration::from_secs(120);
/// Window used to enforce `max_crash_restarts`.
pub(crate) const CRASH_LOOP_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Standard `EX_TEMPFAIL` exit code indicating the child drained cleanly for a staged binary swap.
pub(crate) const EXIT_CODE_UPGRADE_SWAP: i32 = 75;
/// Standard `EX_CONFIG` exit code indicating an intentional non-retryable stop.
pub(crate) const EXIT_CODE_NO_RETRY: i32 = 78;

/// Outcome classification for a supervised child exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildExitAction {
    /// Exit supervisor cleanly with the given exit code.
    Stop(i32),
    /// Child drained cleanly for a staged Cosmovisor-style binary upgrade swap (0ms backoff).
    UpgradeSwap,
    /// Crash detected; restart with exponential backoff unless circuit breaker trips.
    Restart,
}

/// Pure exit-code policy shared by the supervisor loop and unit tests.
#[must_use]
pub(crate) fn classify_child_exit(status: Option<i32>) -> ChildExitAction {
    match status {
        Some(0) => ChildExitAction::Stop(0),
        Some(EXIT_CODE_UPGRADE_SWAP) => ChildExitAction::UpgradeSwap,
        Some(EXIT_CODE_NO_RETRY) => ChildExitAction::Stop(EXIT_CODE_NO_RETRY),
        _ => ChildExitAction::Restart,
    }
}

/// Active canary probation window immediately following a live binary upgrade.
#[derive(Debug, Clone)]
pub(crate) struct CanaryProbation {
    pub(crate) target_version: String,
    pub(crate) probation_window: Duration,
}

/// Returns `true` if a newly upgraded child exited prematurely during canary
/// probation and should automatically roll back to the previous known-good binary.
#[must_use]
pub(crate) fn should_trigger_canary_rollback(
    canary: Option<&CanaryProbation>,
    uptime: Duration,
) -> bool {
    canary.is_some_and(|probation| uptime < probation.probation_window)
}

/// Computes bounded exponential backoff (`1s -> 2s -> 4s -> 8s -> 16s -> 30s`).
#[must_use]
pub(crate) fn backoff_for_streak(streak: u32) -> Duration {
    let shift = streak.saturating_sub(1).min(5);
    Duration::from_secs((1u64 << shift).min(30))
}

/// Filters `--supervise` from CLI arguments forwarded to the supervised child.
#[must_use]
pub(crate) fn filter_child_args(raw_args: &[OsString]) -> Vec<OsString> {
    raw_args
        .iter()
        .skip(1)
        .filter(|arg| arg.as_os_str() != "--supervise")
        .cloned()
        .collect()
}

/// Updates crash-streak state after a crash exit.
/// Returns `Ok(backoff)` to continue respawning or `Err(streak)` if circuit-broken.
pub(crate) fn record_crash_and_check_limit(
    uptime: Duration,
    streak: &mut u32,
    window_start: &mut Instant,
    now: Instant,
    max_restarts: u32,
) -> std::result::Result<Duration, u32> {
    if uptime >= HEALTHY_UPTIME_RESET
        || now.saturating_duration_since(*window_start) > CRASH_LOOP_WINDOW
    {
        *streak = 0;
        *window_start = now;
    }
    *streak = streak.saturating_add(1);
    if *streak > max_restarts {
        return Err(*streak);
    }
    Ok(backoff_for_streak(*streak))
}

/// Returns `true` when this process is the outer `--supervise` parent watchdog.
#[must_use]
pub(crate) fn should_run_supervisor(supervise_flag: bool) -> bool {
    supervise_flag && std::env::var_os(SUPERVISED_CHILD_ENV).is_none()
}

/// Cleans Linux `/proc/self/exe` `" (deleted)"` suffix if the executable was
/// replaced via atomic rename before supervisor path resolution.
#[must_use]
pub(crate) fn clean_resolved_exe_path(path: PathBuf) -> PathBuf {
    #[cfg(unix)]
    if let Some(text) = path.to_str()
        && let Some(stripped) = text.strip_suffix(" (deleted)")
    {
        return PathBuf::from(stripped);
    }
    path
}

struct SupervisorStopSignals {
    #[cfg(unix)]
    sigterm: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    sigint: Option<tokio::signal::unix::Signal>,
}

impl SupervisorStopSignals {
    fn register() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Self {
                sigterm: signal(SignalKind::terminate()).ok(),
                sigint: signal(SignalKind::interrupt()).ok(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    async fn recv(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = async {
                    match self.sigterm.as_mut() {
                        Some(s) => { s.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = async {
                    match self.sigint.as_mut() {
                        Some(s) => { s.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

fn forward_graceful_stop_to_child(child: &tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let pid_str = pid.to_string();
        // Minimal container images such as `debian:bookworm-slim` omit `procps`
        // (`/bin/kill`), so fall back to POSIX `/bin/sh`'s built-in `kill`.
        let signaled = std::process::Command::new("kill")
            .args(["-TERM", &pid_str])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
            || std::process::Command::new("/bin/sh")
                .args(["-c", r#"kill -TERM "$1""#, "--", &pid_str])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
        if !signaled {
            warn!(
                target: "neo::supervisor",
                child_pid = pid,
                "failed to deliver SIGTERM to supervised child via kill or /bin/sh"
            );
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child;
    }
}

/// Runs the blocking parent watchdog loop until clean stop, signal, or circuit-break.
///
/// When `upgrade_dir` is supplied, supports Cosmovisor-style staged binary swaps
/// on `EXIT_CODE_UPGRADE_SWAP` (zero backoff) with automatic canary rollback if
/// the newly promoted binary fails before surviving its probation window.
/// Forwards `SIGTERM`/`SIGINT` cleanly to the supervised child so stopping the
/// supervisor never orphans a live node holding MDBX locks.
pub(crate) fn run_process_supervisor(
    max_crash_restarts: u32,
    upgrade_dir: Option<&Path>,
    shutdown_drain_secs: u64,
) -> Result<i32> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to initialize supervisor signal runtime")?;
    rt.block_on(run_process_supervisor_async(
        max_crash_restarts,
        upgrade_dir,
        shutdown_drain_secs,
    ))
}

async fn run_process_supervisor_async(
    max_crash_restarts: u32,
    upgrade_dir: Option<&Path>,
    shutdown_drain_secs: u64,
) -> Result<i32> {
    let exe = clean_resolved_exe_path(
        std::env::current_exe().context("failed to resolve current neo-node executable")?,
    );
    let raw_args: Vec<OsString> = std::env::args_os().collect();
    let child_args = filter_child_args(&raw_args);
    let canary_window = std::env::var(UPGRADE_CANARY_SECS_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(HEALTHY_UPTIME_RESET, Duration::from_secs);
    let mut streak = 0u32;
    let mut window_start = Instant::now();
    let mut recovering = false;
    let mut active_canary: Option<CanaryProbation> = None;
    let mut stop_signals = SupervisorStopSignals::register();

    info!(
        target: "neo::supervisor",
        exe = %exe.display(),
        upgrade_dir = ?upgrade_dir,
        max_crash_restarts,
        canary_probation_secs = canary_window.as_secs(),
        "neo-node self-supervising process watchdog started"
    );

    loop {
        let mut cmd = tokio::process::Command::new(&exe);
        cmd.args(&child_args)
            .env(SUPERVISED_CHILD_ENV, "1")
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        if let Some(dir) = upgrade_dir {
            cmd.env("NEO_UPGRADE_DIR", dir);
        }
        if recovering {
            cmd.env(RECOVER_AFTER_CRASH_ENV, "1")
                .env(CRASH_RESTART_COUNT_ENV, streak.to_string());
        } else {
            cmd.env_remove(RECOVER_AFTER_CRASH_ENV)
                .env_remove(CRASH_RESTART_COUNT_ENV);
        }

        let started = Instant::now();
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                if let (Some(dir), Some(canary)) = (upgrade_dir, active_canary.take()) {
                    let reason = format!(
                        "upgraded binary '{}' failed to spawn: {err}",
                        canary.target_version
                    );
                    error!(target: "neo::supervisor", %reason, "triggering automatic canary rollback on spawn failure");
                    match crate::ops::upgrade::rollback_to_previous(dir, &exe, &reason) {
                        Ok(restored) => {
                            warn!(
                                target: "neo::supervisor",
                                restored_version = ?restored.active_version,
                                "automatic canary rollback succeeded after spawn failure; respawning previous binary"
                            );
                            recovering = true;
                            continue;
                        }
                        Err(rb_err) => {
                            error!(target: "neo::supervisor", error = %rb_err, "automatic canary rollback failed after spawn error");
                        }
                    }
                }
                return Err(err).with_context(|| {
                    format!("failed to spawn supervised child '{}'", exe.display())
                });
            }
        };
        let mut stop_requested = false;
        let mut force_killed = false;
        // Match the child's systemd shutdown extension (`shutdown_drain_secs + 90s`)
        // so the supervisor never SIGKILLs the child mid-drain or mid-MDBX-flush,
        // clamped so `Instant::checked_add` can never overflow/panic.
        const MAX_STOP_GRACE_SECS: u64 = 365 * 24 * 3600;
        let stop_grace = Duration::from_secs(
            shutdown_drain_secs
                .saturating_add(90)
                .min(MAX_STOP_GRACE_SECS),
        );
        let stop_deadline = tokio::time::sleep(Duration::from_secs(MAX_STOP_GRACE_SECS));
        tokio::pin!(stop_deadline);
        let status: ExitStatus = loop {
            tokio::select! {
                res = child.wait() => {
                    break res.context("failed waiting on supervised neo-node child")?;
                }
                () = stop_signals.recv(), if !stop_requested => {
                    stop_requested = true;
                    info!(
                        target: "neo::supervisor",
                        child_pid = ?child.id(),
                        grace_secs = stop_grace.as_secs(),
                        "supervisor received shutdown signal; forwarding graceful stop to child"
                    );
                    forward_graceful_stop_to_child(&child);
                    let now = tokio::time::Instant::now();
                    let deadline = now
                        .checked_add(stop_grace)
                        .unwrap_or_else(|| now + Duration::from_secs(3600));
                    stop_deadline.as_mut().reset(deadline);
                }
                () = &mut stop_deadline, if stop_requested && !force_killed => {
                    force_killed = true;
                    warn!(
                        target: "neo::supervisor",
                        child_pid = ?child.id(),
                        grace_secs = stop_grace.as_secs(),
                        "supervised child did not exit within grace period; terminating forcefully"
                    );
                    let _ = child.kill().await;
                }
            }
        };
        let uptime = started.elapsed();
        if stop_requested {
            info!(
                target: "neo::supervisor",
                exit_status = %status,
                uptime_secs = uptime.as_secs(),
                "supervised child exited after forwarded shutdown signal; watchdog stopping"
            );
            return Ok(status.code().unwrap_or(0));
        }

        match classify_child_exit(status.code()) {
            ChildExitAction::Stop(code) => {
                if code == EXIT_CODE_NO_RETRY
                    && should_trigger_canary_rollback(active_canary.as_ref(), uptime)
                    && let (Some(dir), Some(canary)) = (upgrade_dir, active_canary.take())
                {
                    let reason = format!(
                        "upgraded binary '{}' exited with config error {code} after {}s (< {}s canary window)",
                        canary.target_version,
                        uptime.as_secs(),
                        canary.probation_window.as_secs()
                    );
                    error!(target: "neo::supervisor", %reason, "triggering automatic canary rollback");
                    match crate::ops::upgrade::rollback_to_previous(dir, &exe, &reason) {
                        Ok(restored) => {
                            warn!(
                                target: "neo::supervisor",
                                restored_version = ?restored.active_version,
                                "automatic canary rollback succeeded; respawning previous binary"
                            );
                            recovering = false;
                            continue;
                        }
                        Err(err) => {
                            error!(target: "neo::supervisor", error = %err, "automatic canary rollback failed");
                        }
                    }
                }
                info!(
                    target: "neo::supervisor",
                    exit_code = code,
                    uptime_secs = uptime.as_secs(),
                    "supervised child exited cleanly; watchdog stopping"
                );
                return Ok(code);
            }
            ChildExitAction::UpgradeSwap => {
                if let Some(dir) = upgrade_dir {
                    match crate::ops::upgrade::read_upgrade_plan(dir) {
                        Ok(Some(plan)) => {
                            match crate::ops::upgrade::apply_verified_plan(dir, &plan, &exe) {
                                Ok(_) => {
                                    info!(
                                        target: "neo::supervisor",
                                        target_version = %plan.target_version,
                                        sha256 = %plan.sha256,
                                        canary_probation_secs = canary_window.as_secs(),
                                        "staged upgrade promoted atomically; respawning immediately"
                                    );
                                    active_canary = Some(CanaryProbation {
                                        target_version: plan.target_version,
                                        probation_window: canary_window,
                                    });
                                    streak = 0;
                                    recovering = false;
                                }
                                Err(err) => {
                                    error!(
                                        target: "neo::supervisor",
                                        error = %err,
                                        "failed to promote staged upgrade; clearing bad plan and respawning current binary"
                                    );
                                    crate::ops::upgrade::clear_upgrade_plan(dir);
                                    recovering = false;
                                }
                            }
                        }
                        Ok(None) => {
                            warn!(
                                target: "neo::supervisor",
                                "child exited with upgrade-swap code 75 but no upgrade-plan.json found; respawning current binary"
                            );
                            recovering = false;
                        }
                        Err(err) => {
                            error!(
                                target: "neo::supervisor",
                                error = %err,
                                "failed to read upgrade-plan.json; respawning current binary"
                            );
                            recovering = false;
                        }
                    }
                }
                // Intentional swap: zero backoff delay before next loop iteration.
            }
            ChildExitAction::Restart => {
                if should_trigger_canary_rollback(active_canary.as_ref(), uptime)
                    && let (Some(dir), Some(canary)) = (upgrade_dir, active_canary.take())
                {
                    let reason = format!(
                        "upgraded binary '{}' crashed ({status}) after {}s (< {}s canary window)",
                        canary.target_version,
                        uptime.as_secs(),
                        canary.probation_window.as_secs()
                    );
                    error!(target: "neo::supervisor", %reason, "triggering automatic canary rollback");
                    match crate::ops::upgrade::rollback_to_previous(dir, &exe, &reason) {
                        Ok(restored) => {
                            warn!(
                                target: "neo::supervisor",
                                restored_version = ?restored.active_version,
                                "automatic canary rollback succeeded; respawning previous binary"
                            );
                            recovering = true;
                            continue;
                        }
                        Err(err) => {
                            error!(target: "neo::supervisor", error = %err, "automatic canary rollback failed");
                        }
                    }
                } else if active_canary
                    .as_ref()
                    .is_some_and(|c| uptime >= c.probation_window)
                {
                    // Canary survived probation; commit permanently before normal crash handling.
                    active_canary = None;
                }

                match record_crash_and_check_limit(
                    uptime,
                    &mut streak,
                    &mut window_start,
                    Instant::now(),
                    max_crash_restarts,
                ) {
                    Ok(backoff) => {
                        warn!(
                            target: "neo::supervisor",
                            exit_status = %status,
                            uptime_secs = uptime.as_secs(),
                            streak,
                            max_crash_restarts,
                            backoff_secs = backoff.as_secs(),
                            "supervised child crashed; respawning with crash-recovery mode"
                        );
                        recovering = true;
                        tokio::select! {
                            () = tokio::time::sleep(backoff) => {}
                            () = stop_signals.recv() => {
                                info!(target: "neo::supervisor", "shutdown signal received during crash backoff; stopping");
                                return Ok(0);
                            }
                        }
                    }
                    Err(final_streak) => {
                        error!(
                            target: "neo::supervisor",
                            exit_status = %status,
                            streak = final_streak,
                            max_crash_restarts,
                            "crash-loop circuit breaker tripped; stopping supervisor"
                        );
                        return Ok(status.code().unwrap_or(1));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_classification_distinguishes_clean_config_upgrade_and_crash() {
        assert_eq!(classify_child_exit(Some(0)), ChildExitAction::Stop(0));
        assert_eq!(
            classify_child_exit(Some(EXIT_CODE_UPGRADE_SWAP)),
            ChildExitAction::UpgradeSwap
        );
        assert_eq!(
            classify_child_exit(Some(EXIT_CODE_NO_RETRY)),
            ChildExitAction::Stop(EXIT_CODE_NO_RETRY)
        );
        assert_eq!(classify_child_exit(Some(1)), ChildExitAction::Restart);
        assert_eq!(classify_child_exit(Some(137)), ChildExitAction::Restart);
        assert_eq!(classify_child_exit(None), ChildExitAction::Restart);

        let canary = CanaryProbation {
            target_version: "v1.3.0".to_string(),
            probation_window: Duration::from_secs(120),
        };
        assert!(should_trigger_canary_rollback(
            Some(&canary),
            Duration::from_secs(10)
        ));
        assert!(!should_trigger_canary_rollback(
            Some(&canary),
            Duration::from_secs(120)
        ));
        assert!(!should_trigger_canary_rollback(
            None,
            Duration::from_secs(1)
        ));
    }

    #[test]
    fn backoff_scales_exponentially_and_caps_at_30s() {
        assert_eq!(backoff_for_streak(1), Duration::from_secs(1));
        assert_eq!(backoff_for_streak(2), Duration::from_secs(2));
        assert_eq!(backoff_for_streak(3), Duration::from_secs(4));
        assert_eq!(backoff_for_streak(5), Duration::from_secs(16));
        assert_eq!(backoff_for_streak(6), Duration::from_secs(30));
        assert_eq!(backoff_for_streak(99), Duration::from_secs(30));
    }

    #[test]
    fn healthy_uptime_resets_crash_streak_and_limit_trips_breaker() {
        let mut streak = 0;
        let start = Instant::now();
        let mut window_start = start;
        assert_eq!(
            record_crash_and_check_limit(
                Duration::from_secs(5),
                &mut streak,
                &mut window_start,
                start + Duration::from_secs(5),
                2
            ),
            Ok(Duration::from_secs(1))
        );
        assert_eq!(
            record_crash_and_check_limit(
                Duration::from_secs(5),
                &mut streak,
                &mut window_start,
                start + Duration::from_secs(10),
                2
            ),
            Ok(Duration::from_secs(2))
        );
        assert_eq!(
            record_crash_and_check_limit(
                Duration::from_secs(5),
                &mut streak,
                &mut window_start,
                start + Duration::from_secs(15),
                2
            ),
            Err(3)
        );
        assert_eq!(
            record_crash_and_check_limit(
                HEALTHY_UPTIME_RESET,
                &mut streak,
                &mut window_start,
                start + Duration::from_secs(150),
                2
            ),
            Ok(Duration::from_secs(1))
        );
        assert_eq!(streak, 1);
    }

    #[test]
    fn filter_child_args_drops_exe_and_supervise_flag() {
        let args = vec![
            OsString::from("neo-node"),
            OsString::from("--supervise"),
            OsString::from("--network"),
            OsString::from("mainnet"),
        ];
        assert_eq!(
            filter_child_args(&args),
            vec![OsString::from("--network"), OsString::from("mainnet")]
        );
    }
}
