//! Process-global RSS memory pressure sampler and adaptive backpressure guard.
//!
//! Protects low-memory nodes (e.g., 4 vCPU / 8 GB RAM edge deployments) from
//! triggering the OS OOM-Killer by scaling prefetch/sync windows down when RSS
//! crosses elevated or critical watermarks.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tracing::{error, info, warn};

/// Environment variable configuring the process RSS budget in MiB (`0` disables alerts).
pub(crate) const RSS_BUDGET_MIB_ENV: &str = "NEO_RSS_BUDGET_MIB";
/// Default process RSS budget (8 GiB) when `NEO_RSS_BUDGET_MIB` is unset.
pub(crate) const DEFAULT_RSS_BUDGET_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MONITOR_INTERVAL: Duration = Duration::from_secs(15);

/// Parses `NEO_RSS_BUDGET_MIB` into bytes (`0` disables pressure alerts; unset or invalid falls back to 8 GiB).
#[must_use]
pub(crate) fn parse_rss_budget_bytes(raw: Option<&str>) -> u64 {
    match raw.map(str::trim) {
        Some(v) if !v.is_empty() => v
            .parse::<u64>()
            .ok()
            .and_then(|mib| mib.checked_mul(1024 * 1024))
            .unwrap_or(DEFAULT_RSS_BUDGET_BYTES),
        _ => DEFAULT_RSS_BUDGET_BYTES,
    }
}

/// Spawns a cooperative background monitor logging RSS pressure transitions
/// against `budget_bytes` (no-op when `budget_bytes == 0`).
pub(crate) fn spawn_memory_pressure_monitor(
    tasks: &crate::startup::BackgroundTasks,
    budget_bytes: u64,
) {
    if budget_bytes == 0 {
        return;
    }
    let budget_mib = budget_bytes / (1024 * 1024);
    tasks.spawn_supervised(
        "memory pressure monitor",
        crate::startup::tasks::TaskRestartPolicy::default(),
        move |shutdown, hb| async move {
            let guard = std::sync::Arc::new(MemoryBudgetGuard::new(budget_bytes));
            let mut last = MemoryPressureLevel::Normal;
            loop {
                tokio::select! {
                    () = tokio::time::sleep(MONITOR_INTERVAL) => {}
                    () = shutdown.cancelled() => break,
                }
                hb.beat();
                let g = std::sync::Arc::clone(&guard);
                let Ok((level, rss_mib, recommended)) = tokio::task::spawn_blocking(move || {
                    let level = g.pressure_level();
                    let rss_mib = g.sample_rss_bytes().unwrap_or(0) / (1024 * 1024);
                    let recommended = g.recommended_prefetch_window(64);
                    (level, rss_mib, recommended)
                })
                .await
                else {
                    continue;
                };
                if level == last {
                    continue;
                }
                match level {
                    MemoryPressureLevel::Normal => info!(
                        target: "neo::memory_guard",
                        rss_mib,
                        budget_mib,
                        recommended_prefetch = recommended,
                        "RSS pressure returned to Normal"
                    ),
                    MemoryPressureLevel::Elevated => warn!(
                        target: "neo::memory_guard",
                        rss_mib,
                        budget_mib,
                        recommended_prefetch = recommended,
                        "RSS pressure Elevated (>=75% of budget); reduce prefetch/sync concurrency"
                    ),
                    MemoryPressureLevel::Critical => error!(
                        target: "neo::memory_guard",
                        rss_mib,
                        budget_mib,
                        recommended_prefetch = recommended,
                        "RSS pressure Critical (>=90% of budget); OOM risk — shrink caches/prefetch"
                    ),
                }
                last = level;
            }
        },
    );
}

/// Current process memory pressure classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemoryPressureLevel {
    /// Well under the configured RSS budget; full prefetch concurrency allowed.
    Normal,
    /// Above the elevated threshold (default 75%); shrink prefetch windows by 50%.
    Elevated,
    /// Above the critical threshold (default 90%); shrink prefetch windows to minimum.
    Critical,
}

/// Adaptive RSS memory budget guard (uses `/proc/self/status` on Linux and Win32 `GetProcessMemoryInfo` on Windows).
#[derive(Debug)]
pub(crate) struct MemoryBudgetGuard {
    budget_bytes: u64,
    elevated_pct: u64,
    critical_pct: u64,
    override_rss_bytes: AtomicU64,
}

impl MemoryBudgetGuard {
    /// Creates a new memory budget guard using default 75% / 90% pressure watermarks.
    #[must_use]
    pub(crate) const fn new(budget_bytes: u64) -> Self {
        Self {
            budget_bytes,
            elevated_pct: 75,
            critical_pct: 90,
            override_rss_bytes: AtomicU64::new(0),
        }
    }

    /// Reads the current process RSS in bytes when supported on the host OS.
    #[must_use]
    pub(crate) fn sample_rss_bytes(&self) -> Option<u64> {
        let overridden = self.override_rss_bytes.load(Ordering::Relaxed);
        if overridden > 0 {
            return Some(overridden);
        }
        read_os_rss_bytes()
    }

    /// Evaluates the current memory pressure level against `budget_bytes`.
    #[must_use]
    pub(crate) fn pressure_level(&self) -> MemoryPressureLevel {
        if self.budget_bytes == 0 {
            return MemoryPressureLevel::Normal;
        }
        let Some(rss) = self.sample_rss_bytes() else {
            return MemoryPressureLevel::Normal;
        };
        let critical_limit = self.budget_bytes.saturating_mul(self.critical_pct) / 100;
        if rss >= critical_limit {
            return MemoryPressureLevel::Critical;
        }
        let elevated_limit = self.budget_bytes.saturating_mul(self.elevated_pct) / 100;
        if rss >= elevated_limit {
            return MemoryPressureLevel::Elevated;
        }
        MemoryPressureLevel::Normal
    }

    /// Scales a nominal prefetch/sync window down under memory pressure.
    #[must_use]
    pub(crate) fn recommended_prefetch_window(&self, base_window: usize) -> usize {
        let base = base_window.max(1);
        match self.pressure_level() {
            MemoryPressureLevel::Normal => base,
            MemoryPressureLevel::Elevated => (base / 2).max(1),
            MemoryPressureLevel::Critical => (base / 8).max(1),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_rss_override_for_test(&self, bytes: u64) {
        self.override_rss_bytes.store(bytes, Ordering::Relaxed);
    }
}

/// Parses anonymous private heap memory (in KiB) from Linux `/proc/self/status`
/// via the single shared parser in `neo_p2p::memory_pressure`.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_status_vm_rss_bytes(status: &str) -> Option<u64> {
    neo_p2p::memory_pressure::parse_proc_status_anon_bytes(status)
}

#[cfg(target_os = "linux")]
fn read_os_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_proc_status_vm_rss_bytes(&status)
}

/// Reads committed private memory (`PrivateUsage`) on Windows so mapped MDBX
/// file pages do not trigger false OOM alerts or prefetch throttling.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn read_os_rss_bytes() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: `PROCESS_MEMORY_COUNTERS_EX` is a plain C struct where zero is a
    // valid initial representation before `GetProcessMemoryInfo` fills it.
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..unsafe { std::mem::zeroed() }
    };
    // SAFETY: `GetCurrentProcess()` returns a valid pseudo-handle and `counters`
    // matches the exact size passed in `cb`.
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
    };
    if ok == 0 {
        return None;
    }
    let bytes = counters.PrivateUsage as u64;
    (bytes > 0).then_some(bytes)
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn read_os_rss_bytes() -> Option<u64> {
    use sysinfo::{Pid, ProcessExt, ProcessRefreshKind, System, SystemExt};
    let pid = Pid::from(std::process::id() as usize);
    let mut sys = System::new();
    let kind = ProcessRefreshKind::new();
    sys.refresh_process_specifics(pid, kind);
    if sys.process(pid).is_some_and(|p| p.memory() == 0) {
        sys.refresh_process_specifics(pid, kind);
    }
    let bytes = sys.process(pid).map(ProcessExt::memory)?;
    (bytes > 0).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_budget_guard_scales_prefetch_windows_across_pressure_levels() {
        let guard = MemoryBudgetGuard::new(1_000);
        guard.set_rss_override_for_test(500);
        assert_eq!(guard.pressure_level(), MemoryPressureLevel::Normal);
        assert_eq!(guard.recommended_prefetch_window(64), 64);

        guard.set_rss_override_for_test(800);
        assert_eq!(guard.pressure_level(), MemoryPressureLevel::Elevated);
        assert_eq!(guard.recommended_prefetch_window(64), 32);

        guard.set_rss_override_for_test(950);
        assert_eq!(guard.pressure_level(), MemoryPressureLevel::Critical);
        assert_eq!(guard.recommended_prefetch_window(64), 8);
        assert_eq!(guard.recommended_prefetch_window(2), 1);
    }

    #[test]
    fn memory_budget_guard_reads_real_host_rss_bytes() {
        let guard = MemoryBudgetGuard::new(0);
        let rss = guard
            .sample_rss_bytes()
            .expect("host OS RSS should be readable on Linux, macOS, and Windows");
        assert!(rss > 0, "observed RSS must be positive");
    }

    #[test]
    fn parse_rss_budget_bytes_handles_defaults_zero_and_invalid() {
        assert_eq!(parse_rss_budget_bytes(None), DEFAULT_RSS_BUDGET_BYTES);
        assert_eq!(parse_rss_budget_bytes(Some("  ")), DEFAULT_RSS_BUDGET_BYTES);
        assert_eq!(parse_rss_budget_bytes(Some("0")), 0);
        assert_eq!(parse_rss_budget_bytes(Some("3584")), 3584 * 1024 * 1024);
        assert_eq!(
            parse_rss_budget_bytes(Some("not-a-number")),
            DEFAULT_RSS_BUDGET_BYTES
        );
    }

    #[test]
    fn parse_proc_status_vm_rss_handles_page_size_independent_kib() {
        let sample = "Name:\tneo-node\nVmPeak:\t  524288 kB\nVmRSS:\t  131072 kB\nThreads:\t12\n";
        assert_eq!(parse_proc_status_vm_rss_bytes(sample), Some(131_072 * 1024));
        assert_eq!(parse_proc_status_vm_rss_bytes("Name:\tneo-node\n"), None);
    }

    #[test]
    fn parse_proc_status_prefers_rss_anon_over_mdbx_mmap_file_pages() {
        let mdbx_sample =
            "Name:\tneo-node\nVmRSS:\t 7800000 kB\nRssAnon:\t  420000 kB\nRssFile:\t 7380000 kB\n";
        let bytes = parse_proc_status_vm_rss_bytes(mdbx_sample).expect("should parse RssAnon");
        assert_eq!(bytes, 420_000 * 1024);

        let guard = MemoryBudgetGuard::new(8 * 1024 * 1024 * 1024);
        guard.set_rss_override_for_test(bytes);
        assert_eq!(guard.pressure_level(), MemoryPressureLevel::Normal);

        let fallback_sub = "VmRSS:\t 7800000 kB\nRssFile:\t 7380000 kB\n";
        assert_eq!(
            parse_proc_status_vm_rss_bytes(fallback_sub),
            Some(420_000 * 1024)
        );
    }
}
