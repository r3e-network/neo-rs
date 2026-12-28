//! Signal handling for graceful shutdown.

use crate::startup::tasks::BackgroundTasks;
use neo_system::NeoSystem;
use std::sync::Arc;
use std::time::Duration;
use tokio::signal;
#[cfg(unix)]
use tokio::signal::unix::SignalKind;
use tracing::{error, info};

/// Parses systemd `WATCHDOG_USEC` / `WATCHDOG_PID` into a keepalive ping interval
/// (half of the configured watchdog deadline, matching `sd_watchdog_enabled`).
pub(crate) fn parse_watchdog_interval(
    watchdog_usec: Option<&str>,
    watchdog_pid: Option<&str>,
    current_pid: u32,
) -> Option<Duration> {
    if let Some(pid_str) = watchdog_pid.map(str::trim).filter(|s| !s.is_empty())
        && pid_str.parse::<u32>().ok() != Some(current_pid)
    {
        return None;
    }
    let usec = watchdog_usec?.trim().parse::<u64>().ok()?;
    if usec < 2 {
        return None;
    }
    Some(Duration::from_micros(usec / 2))
}

/// Sends a best-effort notification datagram (e.g., `READY=1`, `WATCHDOG=1`,
/// `STOPPING=1`) to systemd's `$NOTIFY_SOCKET` on Unix. No-op elsewhere or when
/// `$NOTIFY_SOCKET` is unset.
#[cfg(unix)]
pub(crate) fn notify_systemd(state: &str) {
    if let Some(path) = std::env::var_os("NOTIFY_SOCKET") {
        notify_systemd_to(&path, state);
    }
}

#[cfg(unix)]
pub(crate) fn notify_systemd_to(socket_path: &std::ffi::OsStr, state: &str) {
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixDatagram;
    if socket_path.is_empty() {
        return;
    }
    let Ok(sock) = UnixDatagram::unbound() else {
        return;
    };
    // A full manager queue must not block the supervisor's signal/child loop.
    if sock.set_nonblocking(true).is_err() {
        return;
    }
    #[cfg(target_os = "linux")]
    let target = if let Some(abstract_name) = socket_path.as_bytes().strip_prefix(b"@") {
        use std::os::linux::net::SocketAddrExt;
        std::os::unix::net::SocketAddr::from_abstract_name(abstract_name).ok()
    } else {
        std::os::unix::net::SocketAddr::from_pathname(socket_path).ok()
    };
    #[cfg(not(target_os = "linux"))]
    let target = std::os::unix::net::SocketAddr::from_pathname(socket_path).ok();
    if let Some(addr) = target {
        let _ = sock.send_to_addr(state.as_bytes(), &addr);
    }
}

#[cfg(not(unix))]
pub(crate) fn notify_systemd(_state: &str) {}

/// Handle for stopping the independent systemd watchdog task after flushes finish.
pub(crate) struct SystemdWatchdog {
    cancel: tokio_util::sync::CancellationToken,
    handle: tokio::task::JoinHandle<()>,
}

impl SystemdWatchdog {
    pub(crate) async fn stop(self) {
        self.cancel.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), self.handle).await;
    }
}

/// Spawns a cooperative systemd watchdog keepalive task on its own token so
/// node background tasks can drain before storage flushes while systemd stays fed.
pub(crate) fn spawn_systemd_watchdog(
    background_tasks: &BackgroundTasks,
) -> Option<SystemdWatchdog> {
    let usec = std::env::var("WATCHDOG_USEC").ok();
    let pid = std::env::var("WATCHDOG_PID").ok();
    let interval = parse_watchdog_interval(usec.as_deref(), pid.as_deref(), std::process::id())?;
    let cancel = tokio_util::sync::CancellationToken::new();
    let task_cancel = cancel.clone();
    let registry = background_tasks.health_registry();
    let handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = task_cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let has_critical_breaker = registry
                        .snapshot()
                        .iter()
                        .any(|s| s.critical && s.circuit_broken);
                    if !has_critical_breaker {
                        notify_systemd("WATCHDOG=1");
                    }
                }
            }
        }
    });
    info!(target: "neo", ?interval, "systemd watchdog keepalive enabled");
    Some(SystemdWatchdog { cancel, handle })
}

/// Optional deterministic stopping point for bounded live-sync audits.
/// Parsing is kept separate from environment access so the accepted values can
/// be tested without introducing process-wide environment-variable races.
pub(crate) fn parse_live_stop_height(value: Option<&str>) -> Result<Option<u32>, String> {
    value
        .map(str::parse::<u32>)
        .transpose()
        .map_err(|error| format!("invalid NEO_LIVE_STOP_HEIGHT: {error}"))
}

pub(crate) async fn wait_for_live_stop_height(system: Arc<NeoSystem>, stop_height: u32) {
    loop {
        let current_height = system.current_block_index();
        if current_height >= stop_height {
            info!(
                target: "neo",
                current_height,
                stop_height,
                "reached NEO_LIVE_STOP_HEIGHT; shutting down through the normal flush path"
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub(crate) async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let sigterm = tokio::signal::unix::signal(SignalKind::terminate());
        if let Err(ref err) = sigterm {
            tracing::warn!(target: "neo", error = %err, "failed to install SIGTERM handler");
        }
        let sigquit = tokio::signal::unix::signal(SignalKind::quit());
        if let Err(ref err) = sigquit {
            tracing::warn!(target: "neo", error = %err, "failed to install SIGQUIT handler");
        }
        let mut sigterm = sigterm.ok();
        let mut sigquit = sigquit.ok();
        tokio::select! {
            result = signal::ctrl_c() => {
                match result {
                    Ok(()) => info!(target: "neo", "received SIGINT, shutting down"),
                    Err(err) => error!(target: "neo", error = %err, "failed to wait for SIGINT"),
                }
            }
            _ = async {
                match sigterm.as_mut() {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {
                info!(target: "neo", "received SIGTERM, shutting down");
            }
            _ = async {
                match sigquit.as_mut() {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {
                info!(target: "neo", "received SIGQUIT, shutting down");
            }
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows;
        let mut ctrl_c = windows::ctrl_c().ok();
        let mut ctrl_break = windows::ctrl_break().ok();
        let mut ctrl_close = windows::ctrl_close().ok();
        let mut ctrl_shutdown = windows::ctrl_shutdown().ok();
        if ctrl_c.is_none()
            && ctrl_break.is_none()
            && ctrl_close.is_none()
            && ctrl_shutdown.is_none()
        {
            if let Err(err) = signal::ctrl_c().await {
                error!(target: "neo", error = %err, "failed to wait for shutdown signal");
            } else {
                info!(target: "neo", "shutdown signal received (Ctrl+C)");
            }
            return;
        }
        tokio::select! {
            _ = async { match ctrl_c.as_mut() { Some(s) => { s.recv().await; } None => std::future::pending::<()>().await } } => {
                info!(target: "neo", "shutdown signal received (CTRL_C_EVENT)");
            }
            _ = async { match ctrl_break.as_mut() { Some(s) => { s.recv().await; } None => std::future::pending::<()>().await } } => {
                info!(target: "neo", "shutdown signal received (CTRL_BREAK_EVENT)");
            }
            _ = async { match ctrl_close.as_mut() { Some(s) => { s.recv().await; } None => std::future::pending::<()>().await } } => {
                info!(target: "neo", "shutdown signal received (CTRL_CLOSE_EVENT)");
            }
            _ = async { match ctrl_shutdown.as_mut() { Some(s) => { s.recv().await; } None => std::future::pending::<()>().await } } => {
                info!(target: "neo", "shutdown signal received (CTRL_SHUTDOWN_EVENT)");
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        if let Err(err) = signal::ctrl_c().await {
            error!(target: "neo", error = %err, "failed to wait for shutdown signal");
        } else {
            info!(target: "neo", "shutdown signal received (Ctrl+C)");
        }
    }
}

/// Normal process signals plus the supervising process pipe where requested.
pub(crate) async fn stop_requested(watch_stdin: bool) -> std::io::Result<()> {
    if watch_stdin {
        // EOF also closes a child after a supervisor crash. Use a detached reader
        // so an OS signal never has to wait for Tokio's blocking stdin thread.
        let (closed, wait) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("devnet-lifetime".into())
            .spawn(move || {
                let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
                let _ = closed.send(());
            })?;
        tokio::select! {
            () = wait_for_shutdown_signal() => {},
            _ = wait => {},
        }
    } else {
        wait_for_shutdown_signal().await;
    }
    Ok::<(), std::io::Error>(())
}

#[cfg(test)]
mod tests {
    use super::{parse_live_stop_height, parse_watchdog_interval};
    use std::time::Duration;

    #[test]
    fn watchdog_interval_validates_pid_and_halves_deadline() {
        assert_eq!(parse_watchdog_interval(None, None, 42), None);
        assert_eq!(parse_watchdog_interval(Some("0"), None, 42), None);
        assert_eq!(parse_watchdog_interval(Some("1"), None, 42), None);
        assert_eq!(
            parse_watchdog_interval(Some("30000000"), None, 42),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            parse_watchdog_interval(Some("10000000"), Some("42"), 42),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            parse_watchdog_interval(Some("10000000"), Some("99"), 42),
            None
        );
    }

    #[test]
    fn live_stop_height_is_optional_and_strictly_parsed() {
        assert_eq!(parse_live_stop_height(None), Ok(None));
        assert_eq!(
            parse_live_stop_height(Some("13142000")),
            Ok(Some(13_142_000))
        );
        assert_eq!(
            parse_live_stop_height(Some("4294967295")),
            Ok(Some(u32::MAX))
        );
        assert!(parse_live_stop_height(Some("")).is_err());
        assert!(parse_live_stop_height(Some("-1")).is_err());
        assert!(parse_live_stop_height(Some("4294967296")).is_err());
    }
}
