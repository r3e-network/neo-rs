//! `neo-node doctor` environment and storage health diagnostics.
//!
//! Performs fast, zero-mutation checks with `rustc`-style actionable remediation
//! hints covering storage layout (`RocksDB` vs `MDBX + StaticFiles`), system
//! clock sanity (critical for dBFT consensus), and Linux kernel `vm.max_map_count`.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Severity of one diagnostic check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckSeverity {
    /// Passed with healthy parameters.
    Ok,
    /// Non-fatal issue with a recommended fix.
    Warn,
    /// Blocking issue likely to prevent reliable operation or consensus.
    Fail,
}

/// Result of one `doctor` diagnostic probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DoctorCheck {
    /// Short check name.
    pub(crate) name: &'static str,
    /// Severity classification.
    pub(crate) severity: CheckSeverity,
    /// Observed value/summary.
    pub(crate) detail: String,
    /// Actionable remediation hint when `severity != Ok`.
    pub(crate) hint: Option<String>,
}

/// Upper bound on JSONL journal files inspected by `neo-node doctor` (16 MiB).
const MAX_DOCTOR_JSONL_BYTES: u64 = 16 * 1024 * 1024;

fn validate_jsonl_file(name: &'static str, path: &Path) -> DoctorCheck {
    use std::io::Read as _;
    let Ok(file) = std::fs::File::open(path) else {
        return DoctorCheck {
            name,
            severity: CheckSeverity::Warn,
            detail: format!("unreadable journal at {}", path.display()),
            hint: Some("check file permissions or filesystem health".to_string()),
        };
    };
    let mut buf = Vec::new();
    if file
        .take(MAX_DOCTOR_JSONL_BYTES + 1)
        .read_to_end(&mut buf)
        .is_err()
    {
        return DoctorCheck {
            name,
            severity: CheckSeverity::Warn,
            detail: format!("unreadable journal at {}", path.display()),
            hint: Some("check file permissions or filesystem health".to_string()),
        };
    }
    let bytes = buf.len() as u64;
    if bytes > MAX_DOCTOR_JSONL_BYTES {
        return DoctorCheck {
            name,
            severity: CheckSeverity::Warn,
            detail: format!(
                "journal exceeds {} MiB diagnostic cap at {}",
                MAX_DOCTOR_JSONL_BYTES / (1024 * 1024),
                path.display()
            ),
            hint: Some("inspect or rotate the oversized journal before starting".to_string()),
        };
    }
    let Ok(raw) = String::from_utf8(buf) else {
        return DoctorCheck {
            name,
            severity: CheckSeverity::Warn,
            detail: format!("non-UTF-8 journal at {}", path.display()),
            hint: Some("inspect or truncate the corrupt journal before starting".to_string()),
        };
    };
    let mut valid_lines = 0usize;
    let mut invalid_line = None;
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if serde_json::from_str::<serde_json::Value>(trimmed).is_ok() {
            valid_lines += 1;
        } else {
            invalid_line = Some(idx + 1);
            break;
        }
    }
    if let Some(line_no) = invalid_line {
        DoctorCheck {
            name,
            severity: CheckSeverity::Warn,
            detail: format!(
                "invalid JSON at line {line_no} in {} (journal_bytes={bytes})",
                path.display()
            ),
            hint: Some("inspect or truncate the corrupt trailing line before starting".to_string()),
        }
    } else {
        DoctorCheck {
            name,
            severity: CheckSeverity::Ok,
            detail: format!(
                "persisted={valid_lines} journal_bytes={bytes} path={}",
                path.display()
            ),
            hint: None,
        }
    }
}

/// Runs local zero-mutation diagnostic checks for the given storage path and backend.
#[must_use]
pub(crate) fn run_local_diagnostics(
    storage_path: Option<&Path>,
    backend: &str,
) -> Vec<DoctorCheck> {
    let mut checks = Vec::new();

    // 1) System clock sanity (dBFT consensus requires accurate wall-clock sync).
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) if d.as_secs() >= 1_700_000_000 => checks.push(DoctorCheck {
            name: "system_clock",
            severity: CheckSeverity::Ok,
            detail: format!("unix epoch {}s", d.as_secs()),
            hint: None,
        }),
        _ => checks.push(DoctorCheck {
            name: "system_clock",
            severity: CheckSeverity::Fail,
            detail: "system clock appears unset or skewed into the past".to_string(),
            hint: Some(
                "enable NTP / chrony / Windows Time synchronization before joining dBFT consensus"
                    .to_string(),
            ),
        }),
    }

    // 2) Storage backend & layout check.
    if let Some(path) = storage_path {
        let exists = path.exists();
        let has_mdbx = path.join("mdbx.dat").exists();
        if exists {
            let detected = if has_mdbx { "mdbx" } else { "rocksdb/other" };
            let mismatch = (backend.eq_ignore_ascii_case("rocksdb") && has_mdbx)
                || ((backend.eq_ignore_ascii_case("mdbx")
                    || backend.eq_ignore_ascii_case("hybrid"))
                    && !has_mdbx
                    && path.join("CURRENT").exists());
            if mismatch {
                checks.push(DoctorCheck {
                    name: "storage_layout",
                    severity: CheckSeverity::Fail,
                    detail: format!(
                        "configured backend '{backend}' does not match detected layout '{detected}' at {}",
                        path.display()
                    ),
                    hint: Some("pass the matching --backend flag or re-sync into a fresh data directory".to_string()),
                });
            } else {
                checks.push(DoctorCheck {
                    name: "storage_layout",
                    severity: CheckSeverity::Ok,
                    detail: format!("path={} detected={detected}", path.display()),
                    hint: None,
                });
            }
            let schema_path = path.join("neo_schema.json");
            if schema_path.exists() {
                let raw = std::fs::metadata(&schema_path)
                    .ok()
                    .filter(|m| m.len() <= 64 * 1024)
                    .and_then(|_| std::fs::read_to_string(&schema_path).ok())
                    .unwrap_or_default();
                let parsed: Option<serde_json::Value> = serde_json::from_str(&raw).ok();
                let schema_ver = parsed
                    .as_ref()
                    .and_then(|v| v.get("schema_version"))
                    .and_then(serde_json::Value::as_u64);
                let schema_backend = parsed
                    .as_ref()
                    .and_then(|v| v.get("backend"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown");
                checks.push(DoctorCheck {
                    name: "schema_metadata",
                    severity: if schema_ver
                        == Some(u64::from(
                            crate::ops::schema_version::STORAGE_SCHEMA_VERSION,
                        )) {
                        CheckSeverity::Ok
                    } else {
                        CheckSeverity::Warn
                    },
                    detail: format!("version={schema_ver:?} backend={schema_backend}"),
                    hint: (schema_ver
                        != Some(u64::from(
                            crate::ops::schema_version::STORAGE_SCHEMA_VERSION,
                        )))
                    .then(|| {
                        "check neo-node release notes for storage schema compatibility".to_string()
                    }),
                });
            }
            let anchors_path = path.join("anchors.jsonl");
            if anchors_path.exists() {
                checks.push(validate_jsonl_file("anchor_peers", &anchors_path));
            }
            let deferred_path = path.join("deferred_relay.jsonl");
            if deferred_path.exists() {
                checks.push(validate_jsonl_file("deferred_relay", &deferred_path));
            }
            let oracle_journal = path.join("oracle_pending.jsonl");
            if oracle_journal.exists() {
                checks.push(validate_jsonl_file(
                    "oracle_pending_journal",
                    &oracle_journal,
                ));
            }
            let floor_path = path.join("static").join("seg_floor.meta");
            if floor_path.exists() {
                let floor = std::fs::read(&floor_path)
                    .ok()
                    .and_then(|b| <[u8; 4]>::try_from(b.as_slice()).ok())
                    .map(u32::from_le_bytes);
                checks.push(DoctorCheck {
                    name: "static_pruned_floor",
                    severity: if floor.is_some() {
                        CheckSeverity::Ok
                    } else {
                        CheckSeverity::Warn
                    },
                    detail: match floor {
                        Some(f) => format!("pruned_floor={f} path={}", floor_path.display()),
                        None => format!("unreadable/corrupt marker at {}", floor_path.display()),
                    },
                    hint: floor.is_none().then(|| {
                        "inspect static/seg_floor.meta (expected 4-byte little-endian u32)"
                            .to_string()
                    }),
                });
            }
            let heights_path = path.join("static").join("seg_heights.meta");
            if heights_path.exists() {
                let len = std::fs::metadata(&heights_path).map_or(0, |m| m.len());
                let valid = len.is_multiple_of(8);
                checks.push(DoctorCheck {
                    name: "static_segment_heights",
                    severity: if valid {
                        CheckSeverity::Ok
                    } else {
                        CheckSeverity::Warn
                    },
                    detail: if valid {
                        format!(
                            "indexed_segments={} path={}",
                            len / 8,
                            heights_path.display()
                        )
                    } else {
                        format!(
                            "corrupt size {len} (expected multiple of 8) at {}",
                            heights_path.display()
                        )
                    },
                    hint: (!valid).then(|| {
                        "inspect static/seg_heights.meta (expected repeated 8-byte [segment_id, max_height] u32 LE pairs)"
                            .to_string()
                    }),
                });
            }
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if name_str.starts_with("consensus-watermark-") && name_str.ends_with(".jsonl")
                    {
                        checks.push(validate_jsonl_file("consensus_watermark", &entry.path()));
                    }
                }
            }
            if let Some(free_bytes) = probe_storage_free_bytes(path) {
                checks.push(check_storage_free_bytes(free_bytes));
            }
        } else {
            checks.push(DoctorCheck {
                name: "storage_layout",
                severity: CheckSeverity::Warn,
                detail: format!(
                    "storage path {} does not exist yet (will initialize on start)",
                    path.display()
                ),
                hint: Some(
                    "ensure parent directory is writable with sufficient NVMe free space"
                        .to_string(),
                ),
            });
            if let Some(existing_ancestor) = path.ancestors().find(|a| a.exists())
                && let Some(free_bytes) = probe_storage_free_bytes(existing_ancestor)
            {
                checks.push(check_storage_free_bytes(free_bytes));
            }
        }
    } else {
        checks.push(DoctorCheck {
            name: "storage_layout",
            severity: CheckSeverity::Warn,
            detail: "running with ephemeral in-memory storage".to_string(),
            hint: Some("pass --storage <PATH> --backend mdbx for persistent operation".to_string()),
        });
    }

    // 3) Linux vm.max_map_count advisory for MDBX mmap stability.
    #[cfg(target_os = "linux")]
    if let Ok(raw) = std::fs::read_to_string("/proc/sys/vm/max_map_count")
        && let Ok(val) = raw.trim().parse::<u64>()
    {
        if val < 262_144 {
            checks.push(DoctorCheck {
                name: "vm_max_map_count",
                severity: CheckSeverity::Warn,
                detail: format!("vm.max_map_count={val} (< 262144)"),
                hint: Some(
                    "run `sudo sysctl -w vm.max_map_count=262144` for large MDBX maps".to_string(),
                ),
            });
        } else {
            checks.push(DoctorCheck {
                name: "vm_max_map_count",
                severity: CheckSeverity::Ok,
                detail: format!("vm.max_map_count={val}"),
                hint: None,
            });
        }
    }

    // 3b) Linux /dev/shm free-space advisory (containers commonly default to 64 MiB).
    #[cfg(target_os = "linux")]
    if let Some(free_bytes) = probe_dev_shm_free_bytes(Path::new("/dev/shm")) {
        checks.push(check_dev_shm_free_bytes(free_bytes));
    }

    // 3c) Linux RLIMIT_NOFILE advisory (RocksDB/MDBX + P2P sockets need >= 4096 fds).
    #[cfg(target_os = "linux")]
    if let Ok(limits) = std::fs::read_to_string("/proc/self/limits")
        && let Some(soft_limit) = parse_nofile_soft_limit(&limits)
    {
        checks.push(check_nofile_soft_limit(soft_limit));
    }

    // 4) Process RSS memory budget probe (honors NEO_RSS_BUDGET_MIB).
    let rss_budget = crate::ops::memory_guard::parse_rss_budget_bytes(
        std::env::var(crate::ops::memory_guard::RSS_BUDGET_MIB_ENV)
            .ok()
            .as_deref(),
    );
    let mem_guard = crate::ops::memory_guard::MemoryBudgetGuard::new(rss_budget);
    let budget_label = if rss_budget == 0 {
        "disabled".to_string()
    } else {
        format!("{} MiB", rss_budget / (1024 * 1024))
    };
    let rss_detail = match mem_guard.sample_rss_bytes() {
        Some(bytes) => format!(
            "rss={} MiB budget={budget_label} pressure={:?} suggested_prefetch={}",
            bytes / (1024 * 1024),
            mem_guard.pressure_level(),
            mem_guard.recommended_prefetch_window(64)
        ),
        None => format!(
            "rss=unavailable budget={budget_label} pressure={:?} suggested_prefetch={}",
            mem_guard.pressure_level(),
            mem_guard.recommended_prefetch_window(64)
        ),
    };
    checks.push(DoctorCheck {
        name: "memory_budget",
        severity: match mem_guard.pressure_level() {
            crate::ops::memory_guard::MemoryPressureLevel::Normal => CheckSeverity::Ok,
            crate::ops::memory_guard::MemoryPressureLevel::Elevated => CheckSeverity::Warn,
            crate::ops::memory_guard::MemoryPressureLevel::Critical => CheckSeverity::Fail,
        },
        detail: rss_detail,
        hint: None,
    });

    // 5) Heterogeneous C#/Rust Shadow Canary circuit-breaker status.
    match std::env::var(crate::ops::shadow_canary::SHADOW_CANARY_ENV) {
        Ok(url) if !url.trim().is_empty() => {
            let label = reqwest::Url::parse(url.trim()).map_or_else(
                |_| "configured".to_string(),
                |u| {
                    let host = u.host_str().unwrap_or("unknown");
                    match u.port() {
                        Some(port) => format!("{}://{host}:{port}{}", u.scheme(), u.path()),
                        None => format!("{}://{host}{}", u.scheme(), u.path()),
                    }
                },
            );
            checks.push(DoctorCheck {
                name: "shadow_canary",
                severity: CheckSeverity::Ok,
                detail: format!("armed ({label})"),
                hint: None,
            });
        }
        _ => checks.push(DoctorCheck {
            name: "shadow_canary",
            severity: CheckSeverity::Warn,
            detail: "not configured (optional for non-validator nodes)".to_string(),
            hint: Some(
                "for consensus validators, set NEO_SHADOW_CANARY_RPC to an independent C# v3.11.6 shadow node"
                    .to_string(),
            ),
        }),
    }

    // 6) systemd sd_notify / Watchdog configuration sanity.
    checks.push(check_systemd_watchdog_env(
        std::env::var("NOTIFY_SOCKET").ok().as_deref(),
        std::env::var("WATCHDOG_USEC").ok().as_deref(),
        std::env::var("WATCHDOG_PID").ok().as_deref(),
        std::process::id(),
    ));

    // 7) Unhandled crash forensics / stale boot lock check.
    if let Some(dir) = storage_path {
        let has_crash = dir
            .join(crate::ops::crash_recovery::CRASH_LATEST_FILE)
            .exists();
        let has_lock = dir
            .join(crate::ops::crash_recovery::RUNNING_LOCK_FILE)
            .exists();
        if has_crash || has_lock {
            checks.push(DoctorCheck {
                name: "crash_state",
                severity: CheckSeverity::Warn,
                detail: format!(
                    "previous unclean state detected (crash_bundle={has_crash}, stale_running_lock={has_lock})"
                ),
                hint: Some("restart neo-node (auto-reconciles & quarantines in-flight poison-pill tx) or run `neo-node doctor --repair`".to_owned()),
            });
        } else {
            checks.push(DoctorCheck {
                name: "crash_state",
                severity: CheckSeverity::Ok,
                detail: "no unhandled crash bundle or stale RUNNING.lock".to_owned(),
                hint: None,
            });
        }
    }

    checks
}

/// Summary of safe, non-consensus self-healing repairs performed by [`run_startup_self_heal`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SelfHealReport {
    pub(crate) repaired_files: Vec<String>,
    pub(crate) checks_failed: usize,
}

/// Operational JSONL files safe to truncate torn trailing lines on.
/// `consensus-watermark-*.jsonl` is strictly excluded (never auto-truncated!).
const RECOVERABLE_JSONL_FILES: &[&str] = &[
    "anchors.jsonl",
    "deferred_relay.jsonl",
    "oracle_pending.jsonl",
    "diagnostics-audit.jsonl.actions",
    "diagnostics-audit.jsonl.episodes",
];

/// Repairs recoverable operational JSONL tails before services open those files.
pub(crate) fn repair_recoverable_jsonl_tails(storage_dir: &Path) -> Vec<String> {
    let mut repaired_files = Vec::new();
    for file_name in RECOVERABLE_JSONL_FILES {
        // Explicit defense-in-depth guard: never touch consensus watermarks.
        if file_name.starts_with("consensus-watermark-") {
            continue;
        }
        let path = storage_dir.join(file_name);
        if repair_torn_jsonl_tail(&path).unwrap_or(false) {
            repaired_files.push((*file_name).to_owned());
        }
    }
    repaired_files
}

/// Runs non-destructive self-healing over recoverable operational JSONL tails
/// (backing up any stripped trailing bytes to `<file>.corrupt-tail.bak`) while
/// never modifying `consensus-watermark-*.jsonl` or MDBX ledger data.
pub(crate) fn run_startup_self_heal(storage_dir: &Path, backend: &str) -> SelfHealReport {
    let mut report = SelfHealReport {
        repaired_files: repair_recoverable_jsonl_tails(storage_dir),
        checks_failed: 0,
    };
    let checks = run_local_diagnostics(Some(storage_dir), backend);
    report.checks_failed = checks
        .iter()
        .filter(|c| c.severity == CheckSeverity::Fail)
        .count();
    report
}

/// Truncates a corrupt trailing line from a recoverable JSONL file after backing
/// up the stripped bytes to `<path>.corrupt-tail.bak`. Returns `Ok(true)` if modified.
pub(crate) fn repair_torn_jsonl_tail(path: &Path) -> std::io::Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if file_name.starts_with("consensus-watermark-") {
        return Ok(false);
    }
    let raw = std::fs::read(path)?;
    if raw.is_empty() {
        return Ok(false);
    }
    let text = String::from_utf8_lossy(&raw);
    let mut good_lines = Vec::new();
    let mut bad_lines = Vec::new();
    let mut saw_bad = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if !saw_bad && serde_json::from_str::<serde_json::Value>(line).is_ok() {
            good_lines.push(line);
        } else {
            saw_bad = true;
            bad_lines.push(line);
        }
    }
    if !saw_bad {
        return Ok(false);
    }
    // Only auto-repair when strictly the final line(s) are torn (at most 1 trailing line),
    // preserving fail-closed behavior if the middle of a file was corrupted.
    if bad_lines.len() > 1 {
        return Ok(false);
    }
    let backup_path = std::path::PathBuf::from(format!("{}.corrupt-tail.bak", path.display()));
    neo_primitives::durable_fs::write_file_durable(&backup_path, bad_lines.join("\n").as_bytes())?;
    let mut repaired = good_lines.join("\n");
    if !repaired.is_empty() {
        repaired.push('\n');
    }
    neo_primitives::durable_fs::write_file_durable(path, repaired.as_bytes())?;
    Ok(true)
}

/// Minimum recommended open-file soft limit (`ulimit -n`).
#[cfg(any(target_os = "linux", test))]
pub(crate) const MIN_RECOMMENDED_NOFILE: u64 = 4_096;

/// Parses the soft `Max open files` value from Linux `/proc/self/limits` text.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_nofile_soft_limit(proc_limits: &str) -> Option<u64> {
    for line in proc_limits.lines() {
        if let Some(rest) = line.strip_prefix("Max open files") {
            let soft = rest.split_whitespace().next()?;
            return if soft.eq_ignore_ascii_case("unlimited") {
                Some(u64::MAX)
            } else {
                soft.parse::<u64>().ok()
            };
        }
    }
    None
}

/// Evaluates whether the process `RLIMIT_NOFILE` soft limit is sufficient.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn check_nofile_soft_limit(soft_limit: u64) -> DoctorCheck {
    if soft_limit < MIN_RECOMMENDED_NOFILE {
        DoctorCheck {
            name: "nofile_limit",
            severity: CheckSeverity::Warn,
            detail: format!("soft_limit={soft_limit} (< {MIN_RECOMMENDED_NOFILE})"),
            hint: Some(
                "raise `ulimit -n 65536` (or systemd `LimitNOFILE=65536`) to avoid fd exhaustion under peer/RPC load"
                    .to_string(),
            ),
        }
    } else {
        let label = if soft_limit == u64::MAX {
            "unlimited".to_string()
        } else {
            soft_limit.to_string()
        };
        DoctorCheck {
            name: "nofile_limit",
            severity: CheckSeverity::Ok,
            detail: format!("soft_limit={label}"),
            hint: None,
        }
    }
}

/// Minimum free disk space before warning (10 GiB).
pub(crate) const WARN_STORAGE_FREE_BYTES: u64 = 10 * 1024 * 1024 * 1024;
/// Minimum free disk space before failing pre-flight checks (1 GiB).
pub(crate) const FAIL_STORAGE_FREE_BYTES: u64 = 1024 * 1024 * 1024;

/// Evaluates free disk bytes on the volume backing `--storage`.
pub(crate) fn check_storage_free_bytes(free_bytes: u64) -> DoctorCheck {
    let free_gib = free_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if free_bytes < FAIL_STORAGE_FREE_BYTES {
        DoctorCheck {
            name: "storage_disk_space",
            severity: CheckSeverity::Fail,
            detail: format!("free={free_gib:.2} GiB (< 1 GiB)"),
            hint: Some(
                "free disk space immediately or run `neo-node prune-history` to avoid database corruption"
                    .to_string(),
            ),
        }
    } else if free_bytes < WARN_STORAGE_FREE_BYTES {
        DoctorCheck {
            name: "storage_disk_space",
            severity: CheckSeverity::Warn,
            detail: format!("free={free_gib:.2} GiB (< 10 GiB)"),
            hint: Some(
                "expand storage volume or configure `NEO_MDBX_TIERING=cold_ledger_only` + `NEO_PRUNE_KEEP_BLOCKS`"
                    .to_string(),
            ),
        }
    } else {
        DoctorCheck {
            name: "storage_disk_space",
            severity: CheckSeverity::Ok,
            detail: format!("free={free_gib:.2} GiB"),
            hint: None,
        }
    }
}

/// Strips Windows verbatim path prefixes (`\\?\` / `\\?\UNC\`) so canonicalized
/// paths match `sysinfo` mount points (`D:\`, `\\server\share`).
pub(crate) fn normalize_disk_match_path(path: &Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

pub(crate) fn probe_storage_space_bytes(path: &Path) -> Option<(u64, u64)> {
    use sysinfo::{DiskExt, System, SystemExt};
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let target = normalize_disk_match_path(&canonical);
    let mut system = System::new();
    system.refresh_disks_list();
    let disk = system
        .disks()
        .iter()
        .filter(|disk| target.starts_with(normalize_disk_match_path(disk.mount_point())))
        .max_by_key(|disk| {
            normalize_disk_match_path(disk.mount_point())
                .as_os_str()
                .len()
        })?;
    Some((disk.available_space(), disk.total_space()))
}

pub(crate) fn probe_storage_free_bytes(path: &Path) -> Option<u64> {
    probe_storage_space_bytes(path).map(|(available, _)| available)
}

/// Minimum recommended `/dev/shm` free capacity (256 MiB) for large Linux deployments.
#[cfg(any(target_os = "linux", test))]
pub(crate) const MIN_DEV_SHM_FREE_BYTES: u64 = 256 * 1024 * 1024;

/// Evaluates `/dev/shm` free bytes against [`MIN_DEV_SHM_FREE_BYTES`].
#[cfg(any(target_os = "linux", test))]
pub(crate) fn check_dev_shm_free_bytes(free_bytes: u64) -> DoctorCheck {
    let free_mib = free_bytes / (1024 * 1024);
    if free_bytes < MIN_DEV_SHM_FREE_BYTES {
        DoctorCheck {
            name: "dev_shm_space",
            severity: CheckSeverity::Warn,
            detail: format!("free={free_mib} MiB (< 256 MiB)"),
            hint: Some(
                "increase `/dev/shm` (e.g. Docker `--shm-size=512m` or tmpfs mount) for stable IPC and shared-memory headroom"
                    .to_string(),
            ),
        }
    } else {
        DoctorCheck {
            name: "dev_shm_space",
            severity: CheckSeverity::Ok,
            detail: format!("free={free_mib} MiB"),
            hint: None,
        }
    }
}

#[cfg(target_os = "linux")]
fn probe_dev_shm_free_bytes(path: &Path) -> Option<u64> {
    let output = std::process::Command::new("df")
        .args(["-B1", "--output=avail"])
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines().nth(1)?.trim().parse::<u64>().ok()
}

/// Validates systemd `NOTIFY_SOCKET` / `WATCHDOG_USEC` / `WATCHDOG_PID` environment
/// wiring without mutating process env vars.
pub(crate) fn check_systemd_watchdog_env(
    notify_socket: Option<&str>,
    watchdog_usec: Option<&str>,
    watchdog_pid: Option<&str>,
    current_pid: u32,
) -> DoctorCheck {
    let socket = notify_socket.map(str::trim).filter(|s| !s.is_empty());
    let usec = watchdog_usec.map(str::trim).filter(|s| !s.is_empty());
    match (socket, usec) {
        (None, None) => DoctorCheck {
            name: "systemd_watchdog",
            severity: CheckSeverity::Ok,
            detail: "inactive (not running under systemd Type=notify)".to_string(),
            hint: None,
        },
        (None, Some(raw_usec)) => DoctorCheck {
            name: "systemd_watchdog",
            severity: CheckSeverity::Warn,
            detail: format!("WATCHDOG_USEC={raw_usec} set without NOTIFY_SOCKET"),
            hint: Some(
                "set `Type=notify` and `NotifyAccess=main` in the systemd unit so WATCHDOG=1 pings can be delivered"
                    .to_string(),
            ),
        },
        (Some(sock), None) => DoctorCheck {
            name: "systemd_watchdog",
            severity: CheckSeverity::Ok,
            detail: format!("NOTIFY_SOCKET={sock} (watchdog disabled)"),
            hint: None,
        },
        (Some(sock), Some(raw_usec)) => match crate::startup::parse_watchdog_interval(
            Some(raw_usec),
            watchdog_pid,
            current_pid,
        ) {
            Some(interval) => DoctorCheck {
                name: "systemd_watchdog",
                severity: CheckSeverity::Ok,
                detail: format!("NOTIFY_SOCKET={sock} keepalive_interval={interval:?}"),
                hint: None,
            },
            None => DoctorCheck {
                name: "systemd_watchdog",
                severity: CheckSeverity::Warn,
                detail: format!(
                    "NOTIFY_SOCKET={sock} with inactive/invalid WATCHDOG_USEC={raw_usec} or mismatched WATCHDOG_PID"
                ),
                hint: Some(
                    "ensure WatchdogSec>=1s and WATCHDOG_PID matches the neo-node process PID"
                        .to_string(),
                ),
            },
        },
    }
}

/// Formats diagnostic checks into a readable multi-line report.
#[must_use]
pub(crate) fn format_doctor_report(checks: &[DoctorCheck]) -> String {
    let mut out = String::new();
    for check in checks {
        let tag = match check.severity {
            CheckSeverity::Ok => "[OK]",
            CheckSeverity::Warn => "[WARN]",
            CheckSeverity::Fail => "[FAIL]",
        };
        out.push_str(&format!("{tag:6} {}: {}\n", check.name, check.detail));
        if let Some(ref hint) = check.hint {
            out.push_str(&format!("       help: {hint}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_detects_rocksdb_vs_mdbx_layout_mismatch_and_formats_report() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("mdbx.dat"), b"dummy").expect("mdbx.dat");
        crate::ops::schema_version::check_or_write_schema_metadata(dir.path(), "mdbx", false)
            .expect("schema metadata");
        crate::startup::anchor_store::persist_anchor_peers(
            &dir.path().join("anchors.jsonl"),
            &["198.51.100.7:10333".parse().unwrap()],
            1_700_000_000,
        );
        std::fs::write(dir.path().join("deferred_relay.jsonl"), b"").expect("deferred");
        std::fs::create_dir(dir.path().join("static")).expect("static dir");
        std::fs::write(
            dir.path().join("static").join("seg_floor.meta"),
            5u32.to_le_bytes(),
        )
        .expect("seg floor");
        std::fs::write(
            dir.path().join("static").join("seg_heights.meta"),
            [0u8; 16],
        )
        .expect("seg heights");
        let checks = run_local_diagnostics(Some(dir.path()), "rocksdb");
        assert!(
            checks
                .iter()
                .any(|c| c.name == "storage_layout" && c.severity == CheckSeverity::Fail)
        );
        assert!(
            checks
                .iter()
                .any(|c| c.name == "schema_metadata" && c.severity == CheckSeverity::Ok)
        );
        assert!(
            checks
                .iter()
                .any(|c| c.name == "anchor_peers" && c.detail.contains("persisted=1"))
        );
        assert!(
            checks
                .iter()
                .any(|c| c.name == "deferred_relay" && c.severity == CheckSeverity::Ok)
        );
        assert!(checks.iter().any(|c| {
            c.name == "static_pruned_floor"
                && c.severity == CheckSeverity::Ok
                && c.detail.contains("pruned_floor=5")
        }));
        assert!(checks.iter().any(|c| {
            c.name == "static_segment_heights"
                && c.severity == CheckSeverity::Ok
                && c.detail.contains("indexed_segments=2")
        }));
        let formatted = format_doctor_report(&checks);
        assert!(formatted.contains("[FAIL]"));
        assert!(formatted.contains("help:"));
    }

    #[test]
    fn doctor_validates_systemd_watchdog_env_combinations() {
        assert_eq!(
            check_systemd_watchdog_env(None, None, None, 42).severity,
            CheckSeverity::Ok
        );
        assert_eq!(
            check_systemd_watchdog_env(None, Some("30000000"), None, 42).severity,
            CheckSeverity::Warn
        );
        let active = check_systemd_watchdog_env(
            Some("/run/systemd/notify"),
            Some("30000000"),
            Some("42"),
            42,
        );
        assert_eq!(active.severity, CheckSeverity::Ok);
        assert!(active.detail.contains("15s"));
        assert_eq!(
            check_systemd_watchdog_env(
                Some("/run/systemd/notify"),
                Some("30000000"),
                Some("99"),
                42,
            )
            .severity,
            CheckSeverity::Warn
        );
    }

    #[test]
    fn doctor_checks_dev_shm_free_bytes_threshold() {
        assert_eq!(
            check_dev_shm_free_bytes(64 * 1024 * 1024).severity,
            CheckSeverity::Warn
        );
        assert_eq!(
            check_dev_shm_free_bytes(512 * 1024 * 1024).severity,
            CheckSeverity::Ok
        );
    }

    #[test]
    fn doctor_checks_storage_free_bytes_thresholds() {
        assert_eq!(
            check_storage_free_bytes(512 * 1024 * 1024).severity,
            CheckSeverity::Fail
        );
        assert_eq!(
            check_storage_free_bytes(4 * 1024 * 1024 * 1024).severity,
            CheckSeverity::Warn
        );
        assert_eq!(
            check_storage_free_bytes(64 * 1024 * 1024 * 1024).severity,
            CheckSeverity::Ok
        );
    }

    #[test]
    fn doctor_parses_and_checks_nofile_soft_limit() {
        let sample = "\
Limit                     Soft Limit           Hard Limit           Units
Max cpu time              unlimited            unlimited            seconds
Max open files            1024                 1048576              files
";
        let soft = parse_nofile_soft_limit(sample).expect("parse nofile");
        assert_eq!(soft, 1024);
        assert_eq!(check_nofile_soft_limit(soft).severity, CheckSeverity::Warn);
        assert_eq!(check_nofile_soft_limit(65_536).severity, CheckSeverity::Ok);
        let unlimited =
            "Max open files            unlimited            unlimited            files\n";
        assert_eq!(parse_nofile_soft_limit(unlimited), Some(u64::MAX));
        assert_eq!(
            check_nofile_soft_limit(u64::MAX).severity,
            CheckSeverity::Ok
        );
    }

    #[test]
    fn doctor_normalizes_windows_verbatim_paths_for_disk_matching() {
        let normalized = normalize_disk_match_path(Path::new(r"\\?\D:\tmp\mainnet-full-sync\data"));
        assert!(normalized.to_string_lossy().starts_with(r"D:\"));
        #[cfg(windows)]
        assert!(normalized.starts_with(Path::new(r"D:\")));
        assert_eq!(normalized, Path::new(r"D:\tmp\mainnet-full-sync\data"));
        let unc = normalize_disk_match_path(Path::new(r"\\?\UNC\server\share\neo"));
        assert_eq!(unc, Path::new(r"\\server\share\neo"));
    }
}
