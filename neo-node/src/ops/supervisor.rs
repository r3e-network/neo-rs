//! Self-supervising daemon watchdog (`--supervise`).
//!
//! Spawns the current `neo-node` executable as a monitored child process,
//! forwarding termination signals and automatically respawning after crashes
//! with exponential backoff, healthy-uptime streak resets, crash-recovery
//! environment markers, and a bounded crash-loop circuit breaker.

use super::upgrade::automatic;
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

mod consensus_exit;
#[cfg(unix)]
mod notify;

pub(crate) use consensus_exit::exit_unresponsive_consensus;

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
#[derive(Debug)]
pub(crate) struct CanaryProbation {
    previous: Option<super::upgrade::RecoveryImage>,
    pub(crate) target_version: String,
    pub(crate) sha256: String,
    pub(crate) probation_window: Duration,
}

impl CanaryProbation {
    fn rollback(
        &self,
        dir: &Path,
        target: &Path,
        reason: &str,
    ) -> Result<super::upgrade::UpgradeState> {
        super::upgrade::rollback_canary(dir, target, reason, &self.sha256, self.previous.as_ref())
    }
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

/// End probation before classifying any exit. If a planned swap is cancelled,
/// the same binary restarts with a fresh uptime clock.
fn observe_child_exit(
    status: Option<i32>,
    uptime: Duration,
    canary: &mut Option<CanaryProbation>,
) -> ChildExitAction {
    if !should_trigger_canary_rollback(canary.as_ref(), uptime) {
        *canary = None;
    }
    classify_child_exit(status)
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
    eof: CancellationToken,
    #[cfg(unix)]
    sigterm: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    sigint: Option<tokio::signal::unix::Signal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    Signal,
    Eof,
}

impl SupervisorStopSignals {
    fn register(input: Option<impl std::io::Read + Send + 'static>) -> std::io::Result<Self> {
        // Only the supervisor consumes the outer lifetime pipe. EOF must
        // survive a swap and interrupt backoff even when no child exists.
        let eof = CancellationToken::new();
        if let Some(mut input) = input {
            let shutdown = eof.clone();
            std::thread::Builder::new()
                .name("supervisor-lifetime".into())
                .spawn(move || {
                    let _ = std::io::copy(&mut input, &mut std::io::sink());
                    shutdown.cancel();
                })?;
        }
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                eof,
                sigterm: signal(SignalKind::terminate()).ok(),
                sigint: signal(SignalKind::interrupt()).ok(),
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self { eof })
        }
    }

    async fn recv(&mut self) -> Stop {
        let eof = self.eof.clone();
        tokio::select! {
            biased;
            () = eof.cancelled() => Stop::Eof,
            () = self.recv_signal() => Stop::Signal,
        }
    }

    async fn wait_to_restart(&mut self, backoff: Duration) -> bool {
        tokio::select! {
            biased;
            _ = self.recv() => false,
            () = tokio::time::sleep(backoff) => true,
        }
    }

    async fn recv_signal(&mut self) {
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

/// A service stop cancels any pending swap. The child may already have
/// selected the upgrade path before the supervisor forwarded SIGTERM.
fn requested_stop_exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return if code == EXIT_CODE_UPGRADE_SWAP {
            0
        } else {
            code
        };
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        use tokio::signal::unix::SignalKind;
        if let Some(signal) = status.signal() {
            let kind = SignalKind::from_raw(signal);
            if kind == SignalKind::terminate() || kind == SignalKind::interrupt() {
                return 0;
            }
            // Surface an abnormal termination, including a forced stop
            // after the deadline, without restarting a stopped service.
            return 128 + signal;
        }
    }
    1
}

fn forward_graceful_stop_to_child(
    child: &tokio::process::Child,
    request: Stop,
    grant: &mut Option<consensus_exit::Grant>,
    lifetime: &mut Option<tokio::process::ChildStdin>,
) {
    // Revoke emergency exit before asking the child to drain. Sending both
    // EOF and SIGTERM could make the child treat this as two stop requests.
    drop(grant.take());
    if request == Stop::Eof || cfg!(not(unix)) {
        drop(lifetime.take());
        return;
    }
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
    autoupgrade: bool,
    upgrade_dir: Option<&Path>,
    shutdown_drain_secs: u64,
) -> Result<i32> {
    // The parent never enters startup::run, where child logging is set up.
    // Keep watchdog events on stderr without sharing the child's rotating file.
    let _logging = crate::ops::logging::init_tracing(&Default::default(), false)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to initialize supervisor signal runtime")?;
    rt.block_on(run_process_supervisor_async(
        max_crash_restarts,
        autoupgrade,
        upgrade_dir,
        shutdown_drain_secs,
    ))
}

async fn run_process_supervisor_async(
    max_crash_restarts: u32,
    autoupgrade: bool,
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
    let stop_on_eof = child_args.iter().any(|arg| arg == "--stop-on-eof");
    let mut stop_signals = SupervisorStopSignals::register(stop_on_eof.then(std::io::stdin))?;
    let mut consensus_restarts = consensus_exit::Restarts::default();
    let mut last_swap_attempt: Option<Instant> = None;

    info!(
        target: "neo::supervisor",
        exe = %exe.display(),
        upgrade_dir = ?upgrade_dir,
        max_crash_restarts,
        canary_probation_secs = canary_window.as_secs(),
        "neo-node self-supervising process watchdog started"
    );

    loop {
        if stop_signals.eof.is_cancelled() {
            return Ok(0);
        }
        let mut cmd = tokio::process::Command::new(&exe);
        cmd.args(&child_args)
            .env(SUPERVISED_CHILD_ENV, "1")
            .stdin(if stop_on_eof {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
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

        // Only this supervisor can give its child a private automatic plan.
        // Any inherited environment from an outer service is discarded.
        cmd.env_remove(automatic::HANDOFF_ENV)
            .env_remove(automatic::DELAY_ENV);
        let automatic_work = upgrade_dir.filter(|_| autoupgrade).and_then(|dir| {
            match automatic::handoff(dir) {
                Ok(work) => {
                    cmd.env(automatic::HANDOFF_ENV, work.path());
                    if let Some(attempt) = last_swap_attempt {
                        let remaining = automatic::INTERVAL.saturating_sub(attempt.elapsed());
                        cmd.env(automatic::DELAY_ENV, remaining.as_secs().to_string());
                    }
                    Some(work)
                }
                Err(error) => {
                    warn!(target: "neo::upgrade", %error,
                        "automatic upgrades disabled for this child; check upgrade directory permissions");
                    None
                }
            }
        });

        let mut grant = consensus_exit::Grant::prepare(&mut cmd)
            .inspect_err(|error| {
                warn!(target: "neo::supervisor", %error, "dBFT process fallback unavailable for this child");
            })
            .ok();
        #[cfg(unix)]
        let relay =
            notify::prepare(&mut cmd).context("failed to prepare child notification socket")?;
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
                    match canary.rollback(dir, &exe, &reason) {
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
        let child_pid = child.id();
        // Child::wait closes its attached stdin before polling. Retain the
        // only writer ourselves until a parent stop or this child's exit.
        let mut lifetime = child.stdin.take();
        if let (Some(grant), Some(pid)) = (&mut grant, child_pid)
            && let Err(error) = grant.bind(pid)
        {
            warn!(target: "neo::supervisor", %error, "dBFT process fallback could not be armed");
        }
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
        // A healthy child may never exit. Release the recovery file as soon
        // as its probation window closes, without adding a periodic task.
        let expiry = active_canary
            .as_ref()
            .and_then(|canary| started.checked_add(canary.probation_window));
        let retire = async {
            if let Some(deadline) = expiry {
                tokio::time::sleep_until(deadline.into()).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(retire);
        let status: ExitStatus = loop {
            #[cfg(unix)]
            let notification = notify::forward_one(relay.as_ref());
            #[cfg(not(unix))]
            let notification = std::future::pending::<()>();
            tokio::select! {
                biased;
                request = stop_signals.recv(), if !stop_requested => {
                    stop_requested = true;
                    info!(
                        target: "neo::supervisor",
                        child_pid = ?child.id(),
                        grace_secs = stop_grace.as_secs(),
                        ?request,
                        "supervisor received stop request; forwarding graceful stop to child"
                    );
                    forward_graceful_stop_to_child(&child, request, &mut grant, &mut lifetime);
                    let now = tokio::time::Instant::now();
                    let deadline = now
                        .checked_add(stop_grace)
                        .unwrap_or_else(|| now + Duration::from_secs(3600));
                    stop_deadline.as_mut().reset(deadline);
                }
                res = child.wait() => {
                    break res.context("failed waiting on supervised neo-node child")?;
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
                () = &mut retire, if active_canary.is_some() => active_canary = None,
                () = notification => {}
            }
        };
        let uptime = started.elapsed();
        #[cfg(unix)]
        if let Some(relay) = relay {
            relay.finish();
        }
        if stop_requested || stop_signals.eof.is_cancelled() {
            info!(
                target: "neo::supervisor",
                exit_status = %status,
                uptime_secs = uptime.as_secs(),
                "supervised child exited after stop request; watchdog stopping"
            );
            return Ok(requested_stop_exit_code(status));
        }

        match observe_child_exit(status.code(), uptime, &mut active_canary) {
            ChildExitAction::Stop(code) => {
                if code == EXIT_CODE_NO_RETRY
                    && let (Some(dir), Some(canary)) = (upgrade_dir, active_canary.take())
                {
                    let reason = format!(
                        "upgraded binary '{}' exited with config error {code} after {}s (< {}s canary window)",
                        canary.target_version,
                        uptime.as_secs(),
                        canary.probation_window.as_secs()
                    );
                    error!(target: "neo::supervisor", %reason, "triggering automatic canary rollback");
                    match canary.rollback(dir, &exe, &reason) {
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
                if code == EXIT_CODE_NO_RETRY {
                    error!(
                        target: "neo::supervisor",
                        exit_code = code,
                        uptime_secs = uptime.as_secs(),
                        "supervised child stopped with a configuration error; check the service logs and upgrade status before restarting"
                    );
                } else {
                    info!(
                        target: "neo::supervisor",
                        exit_code = code,
                        uptime_secs = uptime.as_secs(),
                        "supervised child exited cleanly"
                    );
                }
                return Ok(code);
            }
            ChildExitAction::UpgradeSwap => {
                recovering = false;
                if let (Some(dir), Some(pid)) = (upgrade_dir, child_pid) {
                    // A failed install must not put the old binary straight
                    // back into a download, drain and restart loop.
                    last_swap_attempt = Some(Instant::now());
                    match crate::ops::upgrade::apply_triggered_plan(
                        dir,
                        pid,
                        &exe,
                        automatic_work.as_ref().map(tempfile::TempDir::path),
                    ) {
                        Ok(Some((plan, previous))) => {
                            info!(
                                target: "neo::supervisor",
                                target_version = %plan.target_version,
                                sha256 = %plan.sha256,
                                canary_probation_secs = canary_window.as_secs(),
                                "staged upgrade promoted atomically; respawning immediately"
                            );
                            active_canary = Some(CanaryProbation {
                                previous: Some(previous),
                                target_version: plan.target_version,
                                sha256: plan.sha256,
                                probation_window: canary_window,
                            });
                            streak = 0;
                        }
                        Ok(None) => warn!(
                            target: "neo::supervisor",
                            "upgrade plan removed or replaced during drain; respawning current binary"
                        ),
                        Err(err) => error!(
                            target: "neo::supervisor",
                            error = %err,
                            "failed to promote staged upgrade; respawning current binary"
                        ),
                    }
                }
                // Intentional swap: zero backoff delay before next loop iteration.
            }
            ChildExitAction::Restart => {
                let unresponsive = grant.as_ref().is_some_and(|g| g.reported(status.code()));
                if let (Some(dir), Some(canary)) = (upgrade_dir, active_canary.take()) {
                    let reason = format!(
                        "upgraded binary '{}' crashed ({status}) after {}s (< {}s canary window)",
                        canary.target_version,
                        uptime.as_secs(),
                        canary.probation_window.as_secs()
                    );
                    error!(target: "neo::supervisor", %reason, "triggering automatic canary rollback");
                    match canary.rollback(dir, &exe, &reason) {
                        Ok(restored) => {
                            warn!(
                                target: "neo::supervisor",
                                restored_version = ?restored.active_version,
                                "automatic canary rollback succeeded after a crash"
                            );
                            if !unresponsive {
                                recovering = true;
                                continue;
                            }
                        }
                        Err(err) => {
                            error!(target: "neo::supervisor", error = %err, "automatic canary rollback failed");
                        }
                    }
                }

                if unresponsive {
                    warn!(target: "neo::supervisor", ?child_pid,
                        "unresponsive dBFT worker did not exit after cancellation; child reaped");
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
                            "supervised child crashed; entering crash-recovery backoff"
                        );
                        if !stop_signals.wait_to_restart(backoff).await {
                            info!(target: "neo::supervisor", "stop requested during crash backoff; stopping");
                            return Ok(0);
                        }
                        if unresponsive && !consensus_restarts.allow(Instant::now()) {
                            error!(target: "neo::supervisor",
                                "three dBFT worker timeout restarts within 15 minutes; manual intervention required");
                            return Ok(EXIT_CODE_NO_RETRY);
                        }
                        recovering = true;
                    }
                    Err(final_streak) => {
                        error!(
                            target: "neo::supervisor",
                            exit_status = %status,
                            streak = final_streak,
                            max_crash_restarts,
                            "crash-loop circuit breaker tripped; stopping supervisor"
                        );
                        // The original status is logged above. Propagating
                        // it here would let an outer service manager reset
                        // the exhausted restart budget by relaunching us.
                        return Ok(EXIT_CODE_NO_RETRY);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn service_eof_interrupts_backoff_even_when_no_child_is_running() {
        let mut signals = SupervisorStopSignals::register(Some(std::io::empty())).unwrap();
        assert!(
            !tokio::time::timeout(
                Duration::from_secs(5),
                signals.wait_to_restart(Duration::from_secs(30))
            )
            .await
            .unwrap()
        );
        assert!(signals.eof.is_cancelled());
        assert!(!signals.wait_to_restart(Duration::ZERO).await);
    }

    #[cfg(unix)]
    #[test]
    fn requested_stop_supersedes_the_internal_swap_without_hiding_errors() {
        use std::os::unix::process::ExitStatusExt;
        let stopped = |code| requested_stop_exit_code(ExitStatus::from_raw(code << 8));
        assert_eq!(stopped(0), 0);
        assert_eq!(stopped(EXIT_CODE_NO_RETRY), EXIT_CODE_NO_RETRY);
        assert_eq!(stopped(1), 1);
        assert_eq!(stopped(EXIT_CODE_UPGRADE_SWAP), 0);
    }

    #[cfg(unix)]
    #[test]
    fn requested_stop_reports_a_forced_kill_but_accepts_termination() {
        use std::os::unix::process::ExitStatusExt;
        use tokio::signal::unix::SignalKind;
        let stopped = |signal| requested_stop_exit_code(ExitStatus::from_raw(signal));
        assert_eq!(stopped(SignalKind::terminate().as_raw_value()), 0);
        assert_eq!(stopped(SignalKind::interrupt().as_raw_value()), 0);
        assert_eq!(stopped(9), 137); // SIGKILL
    }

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
            previous: None,
            target_version: "v1.3.0".to_string(),
            sha256: "f".repeat(64),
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

        let just_before = canary.probation_window - Duration::from_nanos(1);
        let mut active = Some(canary);
        assert_eq!(
            observe_child_exit(Some(EXIT_CODE_NO_RETRY), just_before, &mut active),
            ChildExitAction::Stop(EXIT_CODE_NO_RETRY)
        );
        assert!(active.is_some());
    }

    #[test]
    fn aborted_swap_cannot_rearm_an_expired_canary() {
        use crate::ops::upgrade::{UPGRADE_PLAN_FILE, apply_triggered_plan};

        let window = Duration::from_secs(120);
        for (uptime, failed) in [(window, false), (window + Duration::from_secs(1), true)] {
            let mut canary = Some(CanaryProbation {
                previous: None,
                target_version: "v1.3.0".to_owned(),
                sha256: "f".repeat(64),
                probation_window: window,
            });
            assert_eq!(
                observe_child_exit(Some(EXIT_CODE_UPGRADE_SWAP), uptime, &mut canary),
                ChildExitAction::UpgradeSwap
            );

            // During drain the second plan was either withdrawn or became unreadable.
            let dir = tempfile::tempdir().unwrap();
            if failed {
                std::fs::write(dir.path().join(UPGRADE_PLAN_FILE), b"{").unwrap();
            }
            let outcome = apply_triggered_plan(dir.path(), 42, &dir.path().join("node"), None);
            if failed {
                assert!(outcome.is_err());
            } else {
                assert!(outcome.unwrap().is_none());
            }
            // A spawn error or a quick crash of the same, already proven
            // binary must not restore the generation before it.
            assert!(canary.is_none());
            assert_eq!(
                observe_child_exit(Some(1), Duration::ZERO, &mut canary),
                ChildExitAction::Restart
            );
            assert!(canary.is_none());
        }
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
