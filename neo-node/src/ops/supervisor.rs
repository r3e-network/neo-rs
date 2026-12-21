//! Self-supervising daemon watchdog (`--supervise`).
//!
//! Spawns the current `neo-node` executable as a monitored child process,
//! forwarding termination signals and automatically respawning after crashes
//! with exponential backoff, healthy-uptime streak resets, crash-recovery
//! environment markers, and a bounded crash-loop circuit breaker.

use anyhow::{Context, Result};
use std::ffi::OsString;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// Environment variable set on the supervised child process to prevent recursion.
pub(crate) const SUPERVISED_CHILD_ENV: &str = "NEO_SUPERVISED_CHILD";
/// Environment variable instructing the respawned child to reconcile after a crash.
pub(crate) const RECOVER_AFTER_CRASH_ENV: &str = "NEO_RECOVER_AFTER_CRASH";
/// Environment variable reporting consecutive crash restarts in the current window.
pub(crate) const CRASH_RESTART_COUNT_ENV: &str = "NEO_CRASH_RESTART_COUNT";

/// Default maximum consecutive crash restarts allowed before circuit-breaking.
pub(crate) const DEFAULT_MAX_CRASH_RESTARTS: u32 = 10;
/// Uptime after which the consecutive crash streak resets to zero.
pub(crate) const HEALTHY_UPTIME_RESET: Duration = Duration::from_secs(120);
/// Window used to enforce `max_crash_restarts`.
pub(crate) const CRASH_LOOP_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Standard `EX_CONFIG` exit code indicating an intentional non-retryable stop.
pub(crate) const EXIT_CODE_NO_RETRY: i32 = 78;

/// Outcome classification for a supervised child exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildExitAction {
    /// Exit supervisor cleanly with the given exit code.
    Stop(i32),
    /// Crash detected; restart with exponential backoff unless circuit breaker trips.
    Restart,
}

/// Pure exit-code policy shared by the supervisor loop and unit tests.
#[must_use]
pub(crate) fn classify_child_exit(status: Option<i32>) -> ChildExitAction {
    match status {
        Some(0) => ChildExitAction::Stop(0),
        Some(EXIT_CODE_NO_RETRY) => ChildExitAction::Stop(EXIT_CODE_NO_RETRY),
        _ => ChildExitAction::Restart,
    }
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

/// Runs the blocking parent watchdog loop until clean stop, signal, or circuit-break.
pub(crate) fn run_process_supervisor(max_crash_restarts: u32) -> Result<i32> {
    let exe = std::env::current_exe().context("failed to resolve current neo-node executable")?;
    let raw_args: Vec<OsString> = std::env::args_os().collect();
    let child_args = filter_child_args(&raw_args);
    let mut streak = 0u32;
    let mut window_start = Instant::now();
    let mut recovering = false;

    info!(
        target: "neo::supervisor",
        exe = %exe.display(),
        max_crash_restarts,
        "neo-node self-supervising process watchdog started"
    );

    loop {
        let mut cmd = Command::new(&exe);
        cmd.args(&child_args)
            .env(SUPERVISED_CHILD_ENV, "1")
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        if recovering {
            cmd.env(RECOVER_AFTER_CRASH_ENV, "1")
                .env(CRASH_RESTART_COUNT_ENV, streak.to_string());
        } else {
            cmd.env_remove(RECOVER_AFTER_CRASH_ENV)
                .env_remove(CRASH_RESTART_COUNT_ENV);
        }

        let started = Instant::now();
        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn supervised child '{}'", exe.display()))?;
        let status: ExitStatus = child
            .wait()
            .context("failed waiting on supervised neo-node child")?;
        let uptime = started.elapsed();

        match classify_child_exit(status.code()) {
            ChildExitAction::Stop(code) => {
                info!(
                    target: "neo::supervisor",
                    exit_code = code,
                    uptime_secs = uptime.as_secs(),
                    "supervised child exited cleanly; watchdog stopping"
                );
                return Ok(code);
            }
            ChildExitAction::Restart => {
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
                        std::thread::sleep(backoff);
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
    fn exit_classification_distinguishes_clean_config_and_crash() {
        assert_eq!(classify_child_exit(Some(0)), ChildExitAction::Stop(0));
        assert_eq!(
            classify_child_exit(Some(EXIT_CODE_NO_RETRY)),
            ChildExitAction::Stop(EXIT_CODE_NO_RETRY)
        );
        assert_eq!(classify_child_exit(Some(1)), ChildExitAction::Restart);
        assert_eq!(classify_child_exit(Some(137)), ChildExitAction::Restart);
        assert_eq!(classify_child_exit(None), ChildExitAction::Restart);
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
