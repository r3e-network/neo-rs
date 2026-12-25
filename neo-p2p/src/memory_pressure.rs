//! Process RSS memory-pressure controller for adaptive P2P prefetch throttling.
//!
//! Protects memory-constrained nodes (4 GB / 8 GB hosts) from OOM kills during
//! catch-up sync by shrinking per-peer block pipelines and pausing speculative
//! prefetch past the urgent frontier when resident memory approaches its soft cap.

use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};
/// Parses anonymous private heap memory from Linux `/proc/self/status`,
/// preferring `RssAnon:` so kernel-reclaimable MDBX `mmap` file pages (`RssFile:`)
/// never trigger false OOM backpressure. Falls back to `VmRSS - RssFile`, then `VmRSS`.
#[must_use]
pub fn parse_proc_status_anon_bytes(status: &str) -> Option<u64> {
    let mut vm_rss_kib: Option<u64> = None;
    let mut rss_anon_kib: Option<u64> = None;
    let mut rss_file_kib: Option<u64> = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("RssAnon:") {
            rss_anon_kib = rest.split_whitespace().next().and_then(|v| v.parse().ok());
        } else if let Some(rest) = line.strip_prefix("RssFile:") {
            rss_file_kib = rest.split_whitespace().next().and_then(|v| v.parse().ok());
        } else if let Some(rest) = line.strip_prefix("VmRSS:") {
            vm_rss_kib = rest.split_whitespace().next().and_then(|v| v.parse().ok());
        }
    }
    let kib = rss_anon_kib
        .or_else(|| {
            vm_rss_kib
                .zip(rss_file_kib)
                .map(|(vm, file)| vm.saturating_sub(file))
        })
        .or(vm_rss_kib)?;
    Some(kib.saturating_mul(1024))
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_meminfo_total_bytes(meminfo: &str) -> Option<u64> {
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kib.saturating_mul(1024));
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
use sysinfo::{Pid, ProcessExt, ProcessRefreshKind, System, SystemExt};

/// Default interval between OS resident-memory samples.
pub const DEFAULT_SAMPLE_INTERVAL: Duration = Duration::from_secs(2);

/// Minimum auto-derived RSS soft limit when total host memory is inspected.
const MIN_SOFT_LIMIT_BYTES: u64 = 512 * 1024 * 1024;

/// Discrete RSS utilization tiers used to scale P2P prefetch windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemoryPressureLevel {
    /// Below 65% of soft limit: full prefetch window.
    Normal,
    /// 65%..80% of soft limit: halve prefetch window.
    Elevated,
    /// 80%..92% of soft limit: quarter prefetch window; pause speculative depth.
    High,
    /// At or above 92% of soft limit: clamp strictly to urgent frontier minimum.
    Critical,
}

impl MemoryPressureLevel {
    #[inline]
    const fn to_u8(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::Elevated => 1,
            Self::High => 2,
            Self::Critical => 3,
        }
    }

    #[inline]
    const fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::Normal,
            1 => Self::Elevated,
            2 => Self::High,
            _ => Self::Critical,
        }
    }

    /// Classifies `rss_bytes / soft_limit_bytes` into a pressure tier.
    #[must_use]
    pub const fn classify(rss_bytes: u64, soft_limit_bytes: u64) -> Self {
        if soft_limit_bytes == 0 {
            return Self::Normal;
        }
        let pct = rss_bytes.saturating_mul(100) / soft_limit_bytes;
        if pct >= 92 {
            Self::Critical
        } else if pct >= 80 {
            Self::High
        } else if pct >= 65 {
            Self::Elevated
        } else {
            Self::Normal
        }
    }

    /// Scales a peer pipeline capacity downward according to current pressure.
    #[must_use]
    pub fn scale_capacity(self, base_capacity: u32, min_capacity: u32) -> u32 {
        let floor = min_capacity.min(base_capacity).max(1);
        match self {
            Self::Normal => base_capacity,
            Self::Elevated => (base_capacity / 2).max(floor),
            Self::High => (base_capacity / 4).max(floor),
            Self::Critical => floor,
        }
    }

    /// Whether speculative prefetch past the urgent frontier is permitted.
    #[must_use]
    pub const fn allows_speculative_prefetch(self) -> bool {
        matches!(self, Self::Normal | Self::Elevated)
    }
}

type RssReader = Arc<dyn Fn() -> u64 + Send + Sync>;

struct SamplerState {
    last_sample: Option<Instant>,
    level: MemoryPressureLevel,
    rss_bytes: u64,
}

/// Rate-limited RSS monitor driving P2P block-pipeline backpressure.
#[derive(Clone)]
pub struct MemoryPressureController {
    soft_limit_bytes: u64,
    sample_interval: Duration,
    created_at: Instant,
    cached_level: Arc<AtomicU8>,
    next_sample_ms: Arc<AtomicU64>,
    reader: RssReader,
    state: Arc<Mutex<SamplerState>>,
}

static DEFAULT_RSS_LIMIT_MB: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DEFAULT_RSS_BUDGET_MIB: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Configures the process-wide default P2P RSS budget (in MiB; `0` means auto).
pub fn configure_default_rss_limits(rss_limit_mb: Option<u64>, rss_budget_mib: Option<u64>) {
    DEFAULT_RSS_LIMIT_MB.store(
        rss_limit_mb.unwrap_or(0),
        std::sync::atomic::Ordering::Relaxed,
    );
    DEFAULT_RSS_BUDGET_MIB.store(
        rss_budget_mib.unwrap_or(0),
        std::sync::atomic::Ordering::Relaxed,
    );
}

impl std::fmt::Debug for MemoryPressureController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock();
        f.debug_struct("MemoryPressureController")
            .field("soft_limit_bytes", &self.soft_limit_bytes)
            .field("sample_interval", &self.sample_interval)
            .field("level", &state.level)
            .field("rss_bytes", &state.rss_bytes)
            .finish()
    }
}

impl Default for MemoryPressureController {
    fn default() -> Self {
        Self::from_env_and_host()
    }
}

impl MemoryPressureController {
    /// Parses `NEO_P2P_RSS_LIMIT_MB` (preferred) or `NEO_RSS_BUDGET_MIB` (fallback),
    /// otherwise deriving 75% of host physical RAM (minimum 512 MiB).
    #[must_use]
    pub fn resolve_soft_limit_bytes(
        p2p_limit_mb: Option<&str>,
        global_budget_mib: Option<&str>,
        host_total_bytes: u64,
    ) -> u64 {
        let host_limit = host_total_bytes
            .saturating_mul(3)
            .checked_div(4)
            .unwrap_or(0)
            .max(MIN_SOFT_LIMIT_BYTES);
        let parse_mb = |raw: Option<&str>| {
            raw.and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|&mb| mb > 0)
                .map(|mb| mb.saturating_mul(1024 * 1024))
        };
        parse_mb(p2p_limit_mb)
            .or_else(|| parse_mb(global_budget_mib))
            .unwrap_or(host_limit)
    }

    /// Creates a controller using host memory and process-wide limits configured via
    /// [`configure_default_rss_limits`].
    #[must_use]
    pub fn from_env_and_host() -> Self {
        #[cfg(target_os = "linux")]
        let total_memory = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|s| parse_proc_meminfo_total_bytes(&s))
            .unwrap_or(0);
        #[cfg(not(target_os = "linux"))]
        let mut sys = {
            let mut s = System::new();
            s.refresh_memory();
            s
        };
        #[cfg(not(target_os = "linux"))]
        let total_memory = sys.total_memory();
        let limit_mb = match DEFAULT_RSS_LIMIT_MB.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            v => Some(v.to_string()),
        };
        let budget_mib = match DEFAULT_RSS_BUDGET_MIB.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            v => Some(v.to_string()),
        };
        let soft_limit_bytes = Self::resolve_soft_limit_bytes(
            limit_mb.as_deref(),
            budget_mib.as_deref(),
            total_memory,
        );

        #[cfg(target_os = "linux")]
        let reader: RssReader = Arc::new(|| {
            let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
                return 0;
            };
            parse_proc_status_anon_bytes(&status).unwrap_or(0)
        });
        #[cfg(not(target_os = "linux"))]
        let reader: RssReader = {
            let pid = Pid::from(std::process::id() as usize);
            // Prime the process entry: in sysinfo 0.29 on Windows, the first
            // `refresh_process_specifics` inserts the process without updating memory.
            sys.refresh_process_specifics(pid, ProcessRefreshKind::new());
            let proc_sys = Arc::new(Mutex::new(sys));
            Arc::new(move || {
                let mut guard = proc_sys.lock();
                guard.refresh_process_specifics(pid, ProcessRefreshKind::new());
                guard.process(pid).map_or(0, ProcessExt::memory)
            })
        };

        Self::with_reader(soft_limit_bytes, DEFAULT_SAMPLE_INTERVAL, reader)
    }

    /// Creates a controller with an explicit soft limit, sample interval, and RSS reader.
    pub fn with_reader(
        soft_limit_bytes: u64,
        sample_interval: Duration,
        reader: RssReader,
    ) -> Self {
        Self {
            soft_limit_bytes,
            sample_interval,
            created_at: Instant::now(),
            cached_level: Arc::new(AtomicU8::new(MemoryPressureLevel::Normal.to_u8())),
            next_sample_ms: Arc::new(AtomicU64::new(0)),
            reader,
            state: Arc::new(Mutex::new(SamplerState {
                last_sample: None,
                level: MemoryPressureLevel::Normal,
                rss_bytes: 0,
            })),
        }
    }

    /// Returns the current pressure level, resampling at most once per `sample_interval`.
    #[must_use]
    pub fn current_level(&self) -> MemoryPressureLevel {
        let now = Instant::now();
        let interval_ms = self.sample_interval.as_millis().min(u128::from(u64::MAX)) as u64;
        if interval_ms > 0 {
            let elapsed_ms = now.saturating_duration_since(self.created_at).as_millis() as u64;
            let next_ms = self.next_sample_ms.load(Ordering::Acquire);
            if next_ms != 0 && elapsed_ms < next_ms {
                return MemoryPressureLevel::from_u8(self.cached_level.load(Ordering::Relaxed));
            }
        }
        {
            let state = self.state.lock();
            if let Some(last) = state.last_sample
                && now.duration_since(last) < self.sample_interval
            {
                return state.level;
            }
        }
        let rss_bytes = (self.reader)();
        let level = MemoryPressureLevel::classify(rss_bytes, self.soft_limit_bytes);
        let mut state = self.state.lock();
        state.last_sample = Some(now);
        state.rss_bytes = rss_bytes;
        state.level = level;
        self.cached_level.store(level.to_u8(), Ordering::Release);
        if interval_ms > 0 {
            let elapsed_ms = now.saturating_duration_since(self.created_at).as_millis() as u64;
            self.next_sample_ms.store(
                elapsed_ms.saturating_add(interval_ms).max(1),
                Ordering::Release,
            );
        }
        level
    }

    /// Returns `scale_capacity` applied under the current (rate-limited) pressure tier.
    #[must_use]
    pub fn scale_pipeline_capacity(&self, base_capacity: u32, min_capacity: u32) -> u32 {
        self.current_level()
            .scale_capacity(base_capacity, min_capacity)
    }

    /// Returns the most recently sampled resident/private memory bytes.
    #[must_use]
    pub fn last_rss_bytes(&self) -> u64 {
        self.state.lock().rss_bytes
    }

    /// Returns whether speculative prefetch past the urgent frontier is currently allowed.
    #[must_use]
    pub fn allows_speculative_prefetch(&self) -> bool {
        self.current_level().allows_speculative_prefetch()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn pressure_levels_scale_pipeline_and_prefetch() {
        assert_eq!(
            MemoryPressureLevel::classify(500, 1000),
            MemoryPressureLevel::Normal
        );
        assert_eq!(
            MemoryPressureLevel::classify(650, 1000),
            MemoryPressureLevel::Elevated
        );
        assert_eq!(
            MemoryPressureLevel::classify(800, 1000),
            MemoryPressureLevel::High
        );
        assert_eq!(
            MemoryPressureLevel::classify(920, 1000),
            MemoryPressureLevel::Critical
        );

        assert_eq!(MemoryPressureLevel::Normal.scale_capacity(800, 100), 800);
        assert_eq!(MemoryPressureLevel::Elevated.scale_capacity(800, 100), 400);
        assert_eq!(MemoryPressureLevel::High.scale_capacity(800, 100), 200);
        assert_eq!(MemoryPressureLevel::Critical.scale_capacity(800, 100), 100);
        assert!(MemoryPressureLevel::Elevated.allows_speculative_prefetch());
        assert!(!MemoryPressureLevel::High.allows_speculative_prefetch());
        assert!(!MemoryPressureLevel::Critical.allows_speculative_prefetch());
    }

    #[test]
    fn controller_rate_limits_os_sampling() {
        let calls = Arc::new(AtomicU64::new(0));
        let rss = Arc::new(AtomicU64::new(100));
        let reader_calls = Arc::clone(&calls);
        let reader_rss = Arc::clone(&rss);
        let controller = MemoryPressureController::with_reader(
            1000,
            Duration::from_secs(60),
            Arc::new(move || {
                reader_calls.fetch_add(1, Ordering::SeqCst);
                reader_rss.load(Ordering::SeqCst)
            }),
        );
        assert_eq!(controller.current_level(), MemoryPressureLevel::Normal);
        rss.store(950, Ordering::SeqCst);
        // Cached sample is reused inside the interval.
        assert_eq!(controller.current_level(), MemoryPressureLevel::Normal);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let uncached_rss = Arc::clone(&rss);
        let uncached = MemoryPressureController::with_reader(
            1000,
            Duration::ZERO,
            Arc::new(move || uncached_rss.load(Ordering::SeqCst)),
        );
        assert_eq!(uncached.current_level(), MemoryPressureLevel::Critical);
        assert!(!uncached.allows_speculative_prefetch());
    }

    #[test]
    fn default_controller_samples_positive_host_rss() {
        let controller = MemoryPressureController::default();
        let rss = (controller.reader)();
        assert!(rss > 0, "expected real host RSS > 0 bytes, got {rss}");
    }

    #[test]
    fn resolve_soft_limit_prefers_p2p_env_then_global_budget_then_host() {
        let host = 8 * 1024 * 1024 * 1024;
        assert_eq!(
            MemoryPressureController::resolve_soft_limit_bytes(Some("2048"), Some("3584"), host),
            2048 * 1024 * 1024
        );
        assert_eq!(
            MemoryPressureController::resolve_soft_limit_bytes(None, Some("3584"), host),
            3584 * 1024 * 1024
        );
        assert_eq!(
            MemoryPressureController::resolve_soft_limit_bytes(Some("0"), Some(" "), host),
            host * 3 / 4
        );
    }

    #[test]
    fn parse_proc_status_anon_bytes_ignores_mdbx_mmap_file_pages() {
        let status =
            "Name:\tneo-node\nVmRSS:\t 7800000 kB\nRssAnon:\t  420000 kB\nRssFile:\t 7380000 kB\n";
        let bytes = parse_proc_status_anon_bytes(status).expect("should parse RssAnon");
        assert_eq!(bytes, 420_000 * 1024);
        assert_eq!(
            MemoryPressureLevel::classify(bytes, 8 * 1024 * 1024 * 1024),
            MemoryPressureLevel::Normal
        );

        let no_anon = "VmRSS:\t 7800000 kB\nRssFile:\t 7380000 kB\n";
        assert_eq!(parse_proc_status_anon_bytes(no_anon), Some(420_000 * 1024));

        let rss_only = "VmRSS:\t  131072 kB\n";
        assert_eq!(parse_proc_status_anon_bytes(rss_only), Some(131_072 * 1024));
        assert_eq!(parse_proc_status_anon_bytes("Name:\tneo-node\n"), None);
    }

    #[test]
    fn parse_proc_meminfo_total_bytes_reads_kib() {
        let meminfo = "MemTotal:       16384000 kB\nMemFree:         4000000 kB\n";
        assert_eq!(
            parse_proc_meminfo_total_bytes(meminfo),
            Some(16_384_000 * 1024)
        );
        assert_eq!(parse_proc_meminfo_total_bytes("MemFree: 100 kB\n"), None);
    }
}
