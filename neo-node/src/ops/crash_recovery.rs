//! Crash forensics, in-flight poison-pill breadcrumbs, boot sentinels, and
//! post-crash self-recovery.
//!
//! Ensures unclean exits (panics, OOM kills, power loss) leave a secret-scrubbed
//! diagnostic bundle without touching keys or `consensus-watermark-*.jsonl`,
//! and automatically quarantine any crash-inducing unconfirmed transaction on
//! restart before `mempool.snapshot` reload or P2P ingress begins.

use crate::ops::flight_recorder::FlightRecorder;
use neo_primitives::durable_fs::write_file_durable;
use neo_primitives::{UInt256, time_provider::unix_millis};
use neo_system::NeoSystem;
use neo_system::mempool::BlacklistDimension;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tracing::{error, info, warn};

/// Active-boot lock/sentinel file stored inside the node data directory.
pub(crate) const RUNNING_LOCK_FILE: &str = "RUNNING.lock";
/// Atomic forensics report written by the panic hook before process exit.
pub(crate) const CRASH_LATEST_FILE: &str = "crash-latest.json";
/// Archived copy of the most recently recovered crash report.
pub(crate) const CRASH_RECOVERED_FILE: &str = "crash-recovered-last.json";
/// Bounded append-only crash history ledger inside the node data directory.
pub(crate) const CRASH_HISTORY_FILE: &str = "crash-history.jsonl";
/// Maximum entries retained in `crash-history.jsonl`.
const MAX_CRASH_HISTORY_ENTRIES: usize = 64;
/// Number of fixed thread-local breadcrumb slots.
const BREADCRUMB_SLOTS: usize = 64;
/// Maximum secret-scrubbed message length recorded in crash reports.
const MAX_CRASH_TEXT_LEN: usize = 512;
/// Quarantine TTL applied to a crash-inducing poison-pill transaction (15 min).
const POISON_PILL_TTL_MS: u64 = 900_000;

/// Metadata describing what the current thread was executing during a crash.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InFlightBreadcrumb {
    pub(crate) subsystem: String,
    pub(crate) block_height: u32,
    pub(crate) tx_hash: Option<String>,
    pub(crate) script_hash: Option<String>,
    pub(crate) started_at_ms: u64,
}

#[derive(Debug)]
struct BreadcrumbRegistry {
    slots: Vec<Mutex<Option<(u64, InFlightBreadcrumb)>>>,
}

impl BreadcrumbRegistry {
    fn new() -> Self {
        let mut slots = Vec::with_capacity(BREADCRUMB_SLOTS);
        for _ in 0..BREADCRUMB_SLOTS {
            slots.push(Mutex::new(None));
        }
        Self { slots }
    }

    fn thread_key() -> u64 {
        let mut hasher = DefaultHasher::new();
        std::thread::current().id().hash(&mut hasher);
        hasher.finish()
    }

    fn slot_for(key: u64) -> usize {
        (key as usize) % BREADCRUMB_SLOTS
    }

    fn set(&self, crumb: InFlightBreadcrumb) -> (u64, usize) {
        let key = Self::thread_key();
        let idx = Self::slot_for(key);
        *self.slots[idx].lock() = Some((key, crumb));
        (key, idx)
    }

    fn clear(&self, key: u64, idx: usize) {
        let mut guard = self.slots[idx].lock();
        if guard.as_ref().is_some_and(|(k, _)| *k == key) {
            *guard = None;
        }
    }

    fn get_current_thread(&self) -> Option<InFlightBreadcrumb> {
        let key = Self::thread_key();
        let idx = Self::slot_for(key);
        self.slots[idx]
            .lock()
            .as_ref()
            .filter(|(k, _)| *k == key)
            .map(|(_, c)| c.clone())
    }
}

fn global_breadcrumbs() -> &'static BreadcrumbRegistry {
    static REGISTRY: OnceLock<BreadcrumbRegistry> = OnceLock::new();
    REGISTRY.get_or_init(BreadcrumbRegistry::new)
}

/// RAII guard recording the current thread's active subsystem / unconfirmed tx.
#[derive(Debug)]
pub(crate) struct BreadcrumbGuard {
    key: u64,
    idx: usize,
}

impl BreadcrumbGuard {
    pub(crate) fn enter(
        subsystem: &'static str,
        block_height: u32,
        tx_hash: Option<UInt256>,
        script_hash: Option<[u8; 32]>,
    ) -> Self {
        let (key, idx) = global_breadcrumbs().set(InFlightBreadcrumb {
            subsystem: subsystem.to_owned(),
            block_height,
            tx_hash: tx_hash.map(|h| h.to_string()),
            script_hash: script_hash.map(neo_cryptography::Hex::encode),
            started_at_ms: unix_millis(),
        });
        Self { key, idx }
    }
}

impl Drop for BreadcrumbGuard {
    fn drop(&mut self) {
        global_breadcrumbs().clear(self.key, self.idx);
    }
}

/// Secret-scrubbed panic forensics bundle written to `<storage>/crash-latest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CrashForensicsBundle {
    pub(crate) timestamp_ms: u64,
    pub(crate) kind: String,
    pub(crate) message: String,
    pub(crate) location: Option<String>,
    pub(crate) thread: String,
    pub(crate) block_height: u32,
    pub(crate) rss_mb: u64,
    pub(crate) in_flight: Option<InFlightBreadcrumb>,
    pub(crate) flight_dump_path: Option<String>,
}

/// Post-mortem summary produced when startup reconciles a prior crash or unclean exit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CrashPostmortem {
    pub(crate) detected_at_ms: u64,
    pub(crate) kind: String,
    pub(crate) message: String,
    pub(crate) block_height: u32,
    pub(crate) quarantined_targets: Vec<String>,
    pub(crate) repaired_files: Vec<String>,
}

/// Boot sentinel persisted in `<storage>/RUNNING.lock` until clean shutdown.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BootSentinel {
    pid: u32,
    started_at_ms: u64,
    boot_height: u32,
}

#[derive(Debug)]
struct CrashHookContext {
    storage_dir: Option<PathBuf>,
    flight_recorder: Option<Arc<FlightRecorder>>,
    current_height: Arc<AtomicU32>,
    fatal_flag: Arc<AtomicBool>,
}

static CRASH_HOOK_CTX: OnceLock<CrashHookContext> = OnceLock::new();
static CRASH_HOOK_INSTALLED: OnceLock<()> = OnceLock::new();
static RECOVERED_CRASHES_COUNT: AtomicU64 = AtomicU64::new(0);

/// Returns total recovered crashes recorded in this process lifetime.
#[allow(dead_code)]
pub(crate) fn recovered_crashes_count() -> u64 {
    RECOVERED_CRASHES_COUNT.load(Ordering::Acquire)
}

/// Scrubs WIF, NEP-2, PEM, auth headers, and labeled secrets from panic text.
#[must_use]
pub(crate) fn redact_crash_text(raw: &str) -> String {
    #[cfg(feature = "ai-diagnostics")]
    let scrubbed = neo_probe::ai_agent::redact_secrets_in_text(raw);
    #[cfg(not(feature = "ai-diagnostics"))]
    let scrubbed = fallback_redact(raw);
    if scrubbed.len() > MAX_CRASH_TEXT_LEN {
        let mut end = MAX_CRASH_TEXT_LEN;
        while end > 0 && !scrubbed.is_char_boundary(end) {
            end -= 1;
        }
        scrubbed[..end].to_owned()
    } else {
        scrubbed
    }
}

#[cfg(not(feature = "ai-diagnostics"))]
fn fallback_redact(input: &str) -> String {
    let mut out = input.to_owned();
    for needle in [
        "password=",
        "passwd=",
        "secret=",
        "token=",
        "api_key=",
        "apikey=",
    ] {
        let mut cursor = 0usize;
        loop {
            let lower = out[cursor..].to_ascii_lowercase();
            let Some(rel) = lower.find(needle) else {
                break;
            };
            let start = cursor + rel + needle.len();
            let end = out[start..]
                .find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '&' | '"' | '\''))
                .map_or(out.len(), |off| start + off);
            out.replace_range(start..end, "[REDACTED]");
            cursor = start + "[REDACTED]".len();
        }
    }
    out
}

/// Installs the global secret-scrubbed panic hook once per process.
pub(crate) fn install_crash_panic_hook(
    storage_dir: Option<PathBuf>,
    flight_recorder: Option<Arc<FlightRecorder>>,
    current_height: Arc<AtomicU32>,
    fatal_flag: Arc<AtomicBool>,
) {
    let _ = CRASH_HOOK_CTX.set(CrashHookContext {
        storage_dir,
        flight_recorder,
        current_height,
        fatal_flag,
    });
    CRASH_HOOK_INSTALLED.get_or_init(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // A local witness read or simulation can unwind into its own
            // worker. It reports the error there, without exposing the panic
            // payload. Never clear a fatal flag set by a different task.
            if neo_execution::ledger::validation::transaction_workers::in_disposable_transaction_job() {
                return;
            }
            let message_raw = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_owned()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "non-string panic payload".to_owned()
            };
            let message = redact_crash_text(&message_raw);
            let location = info
                .location()
                .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()));
            let thread = std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_owned();
            let in_flight = global_breadcrumbs().get_current_thread();

            if let Some(ctx) = CRASH_HOOK_CTX.get() {
                ctx.fatal_flag.store(true, Ordering::Release);
                let dump_path = ctx
                    .flight_recorder
                    .as_ref()
                    .and_then(|fr| fr.force_dump("panic"));
                let rss_mb = crate::ops::memory_guard::MemoryBudgetGuard::new(1)
                    .sample_rss_bytes()
                    .unwrap_or(0)
                    / (1024 * 1024);
                let bundle = CrashForensicsBundle {
                    timestamp_ms: unix_millis(),
                    kind: "panic".to_owned(),
                    message: message.clone(),
                    location: location.clone(),
                    thread: thread.clone(),
                    block_height: ctx.current_height.load(Ordering::Acquire),
                    rss_mb,
                    in_flight: in_flight.clone(),
                    flight_dump_path: dump_path.map(|p| p.display().to_string()),
                };
                if let Some(dir) = ctx.storage_dir.as_deref() {
                    let _ = write_crash_bundle(dir, &bundle);
                }
            }
            error!(
                target: "neo::crash",
                thread = %thread,
                location = ?location,
                message = %message,
                in_flight = ?in_flight,
                "panic captured by crash forensics hook"
            );
            prev(info);
        }));
    });
}

fn write_crash_bundle(storage_dir: &Path, bundle: &CrashForensicsBundle) -> std::io::Result<()> {
    static HISTORY_LOCK: parking_lot::Mutex<()> = parking_lot::const_mutex(());
    let _guard = HISTORY_LOCK.lock();

    let latest_path = storage_dir.join(CRASH_LATEST_FILE);
    let encoded = serde_json::to_vec_pretty(bundle)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    write_file_durable(&latest_path, &encoded)?;

    let history_path = storage_dir.join(CRASH_HISTORY_FILE);
    let mut lines: Vec<String> = std::fs::read_to_string(&history_path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_owned)
        .collect();
    if let Ok(line) = serde_json::to_string(bundle) {
        lines.push(line);
    }
    if lines.len() > MAX_CRASH_HISTORY_ENTRIES {
        let drop_n = lines.len() - MAX_CRASH_HISTORY_ENTRIES;
        lines.drain(..drop_n);
    }
    let mut buf = lines.join("\n");
    buf.push('\n');
    write_file_durable(&history_path, buf.as_bytes())
}

/// Writes the active-boot sentinel `<storage>/RUNNING.lock`.
pub(crate) fn write_running_lock(storage_dir: &Path, boot_height: u32) {
    let sentinel = BootSentinel {
        pid: std::process::id(),
        started_at_ms: unix_millis(),
        boot_height,
    };
    if let Ok(bytes) = serde_json::to_vec(&sentinel) {
        let _ = write_file_durable(&storage_dir.join(RUNNING_LOCK_FILE), &bytes);
    }
}

/// Removes `<storage>/RUNNING.lock` during a clean shutdown and archives any
/// `crash-latest.json` left by a caught/recovered non-fatal panic so the next
/// clean boot does not misclassify it as an unrecovered crash.
pub(crate) fn clear_running_lock(storage_dir: &Path) {
    let path = storage_dir.join(RUNNING_LOCK_FILE);
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }
    let latest_crash = storage_dir.join(CRASH_LATEST_FILE);
    if latest_crash.exists() {
        let archived = storage_dir.join(CRASH_RECOVERED_FILE);
        if std::fs::rename(&latest_crash, &archived).is_err() {
            let _ = std::fs::remove_file(&latest_crash);
        }
    }
}

/// Returns whether a prior crash marker or recovery env var requests startup reconciliation.
pub(crate) fn has_recovery_trigger(storage_dir: &Path) -> bool {
    storage_dir.join(CRASH_LATEST_FILE).exists()
        || storage_dir.join(RUNNING_LOCK_FILE).exists()
        || std::env::var_os(crate::ops::supervisor::RECOVER_AFTER_CRASH_ENV).is_some()
}

/// Detects an unhandled prior crash (`crash-latest.json` or stale `RUNNING.lock`),
/// quarantines any in-flight poison-pill unconfirmed transaction into `TxAnomalyFirewall`,
/// archives the bundle, and returns a sanitized [`CrashPostmortem`].
#[cfg(test)]
pub(crate) fn reconcile_previous_boot(
    storage_dir: &Path,
    backend: &str,
    system: &Arc<NeoSystem>,
) -> Option<CrashPostmortem> {
    reconcile_previous_boot_with_repairs(storage_dir, backend, system, None)
}

/// Same as [`reconcile_previous_boot`], reusing `pre_repaired` when JSONL tails
/// were already repaired before operational services opened their handles.
pub(crate) fn reconcile_previous_boot_with_repairs(
    storage_dir: &Path,
    backend: &str,
    system: &Arc<NeoSystem>,
    pre_repaired: Option<Vec<String>>,
) -> Option<CrashPostmortem> {
    let latest_path = storage_dir.join(CRASH_LATEST_FILE);
    let lock_path = storage_dir.join(RUNNING_LOCK_FILE);
    let has_crash_bundle = latest_path.exists();
    let has_stale_lock = lock_path.exists();
    let supervised_recover =
        std::env::var_os(crate::ops::supervisor::RECOVER_AFTER_CRASH_ENV).is_some();

    if !has_crash_bundle && !has_stale_lock && !supervised_recover {
        return None;
    }

    let repaired_files = pre_repaired.unwrap_or_else(|| {
        crate::ops::doctor::run_startup_self_heal(storage_dir, backend).repaired_files
    });
    let now_ms = unix_millis();
    let mut quarantined_targets = Vec::new();
    let (kind, message, block_height) = if has_crash_bundle {
        let parsed = std::fs::read_to_string(&latest_path)
            .ok()
            .and_then(|txt| serde_json::from_str::<CrashForensicsBundle>(&txt).ok());
        if let Some(bundle) = parsed {
            // A restore breadcrumb identifies one unconfirmed transaction.
            // The script digest is diagnostic only. Unrelated payments and
            // read-only calls can legitimately use the exact same script.
            if bundle.kind == "panic"
                && let Some(ref crumb) = bundle.in_flight
                && crumb.subsystem == "mempool_restore"
                && let Some(ref tx_hex) = crumb.tx_hash
                && let Ok(hash) = UInt256::parse(tx_hex)
            {
                let entry = system.blacklist_and_evict(
                    BlacklistDimension::TxHash(hash),
                    POISON_PILL_TTL_MS,
                    "transaction in flight during a mempool restore panic",
                    "crash_recovery_poison_pill",
                    false,
                    now_ms,
                );
                quarantined_targets.push(entry.target_display);
            }
            (
                bundle.kind,
                redact_crash_text(&bundle.message),
                bundle.block_height,
            )
        } else {
            (
                "corrupt_crash_bundle".to_owned(),
                "previous crash-latest.json was unreadable".to_owned(),
                system.current_block_index(),
            )
        }
    } else {
        (
            "unclean_exit".to_owned(),
            "stale RUNNING.lock detected (previous exit bypassed clean shutdown; possible SIGKILL/OOM/power loss)".to_owned(),
            system.current_block_index(),
        )
    };

    if has_crash_bundle {
        let archived = storage_dir.join(CRASH_RECOVERED_FILE);
        if let Err(err) = neo_primitives::durable_fs::replace_file_durable(&latest_path, &archived)
        {
            tracing::warn!(
                target: "neo",
                error = %err,
                "failed to archive crash-latest.json; removing source to prevent recovery loop"
            );
            let _ = std::fs::remove_file(&latest_path);
        }
    }

    RECOVERED_CRASHES_COUNT.fetch_add(1, Ordering::AcqRel);
    let postmortem = CrashPostmortem {
        detected_at_ms: now_ms,
        kind,
        message,
        block_height,
        quarantined_targets,
        repaired_files,
    };
    warn!(
        target: "neo::crash",
        kind = %postmortem.kind,
        block_height = postmortem.block_height,
        quarantined = ?postmortem.quarantined_targets,
        repaired = ?postmortem.repaired_files,
        "recovered from previous unclean exit"
    );
    info!(target: "neo::crash", message = %postmortem.message, "crash postmortem summary");
    Some(postmortem)
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_protocol::ProtocolSettings;

    // The panic hook is process-global. Run just this case in a child so
    // parallel tests still use the harness's original diagnostics.
    #[test]
    #[cfg(panic = "unwind")]
    fn a_caught_trial_does_not_disable_node_health() {
        use neo_execution::ledger::validation::transaction_workers::{
            TrialFailure, run_transaction_trial,
        };
        use neo_protocol::payloads::Transaction;
        use neo_storage::persistence::{Store, StoreCache, providers::memory_store::MemoryStore};
        use neo_storage::{StorageItem, StorageKey};
        use std::time::{Duration, Instant};

        const CHILD: &str = "NEO_RS_TEST_ISOLATED_TRIAL_HOOK";
        const DONE: &str = "isolated trial hook assertions completed";
        const PRIVATE: &str = "disposable trial detail";
        let dir = tempfile::tempdir().unwrap();
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .current_dir(dir.path())
                .args([
                    "--exact",
                    "ops::crash_recovery::tests::a_caught_trial_does_not_disable_node_health",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains(DONE),
                "{stdout}\n{stderr}"
            );
            assert!(!stdout.contains(PRIVATE) && !stderr.contains(PRIVATE));
            return;
        }

        let store = MemoryStore::new();
        let snapshot = || StoreCache::new_from_snapshot(store.snapshot());
        let mut writer = snapshot();
        writer.update(StorageKey::create(-7, 1), StorageItem::from_bytes(vec![0]));
        writer.try_commit().unwrap();
        drop(writer);
        let fatal = Arc::new(AtomicBool::new(false));
        install_crash_panic_hook(
            Some(dir.path().to_path_buf()),
            None,
            Arc::new(AtomicU32::new(7)),
            fatal.clone(),
        );
        let latest = dir.path().join(CRASH_LATEST_FILE);
        let run = |nonce, fail: bool| {
            let mut tx = Transaction::new();
            tx.set_nonce(nonce);
            tx.set_script(vec![neo_vm::OpCode::PUSH1.byte()]);
            run_transaction_trial(
                &tx,
                snapshot(),
                Instant::now() + Duration::from_secs(5),
                move |_, _| {
                    assert!(!fail, "{PRIVATE}");
                    42
                },
            )
        };
        assert_eq!(run(1, true), Err(TrialFailure::Busy));
        assert!(
            !fatal.load(Ordering::Acquire),
            "isolated read marked the node fatal"
        );
        assert!(!latest.exists() && !dir.path().join(CRASH_HISTORY_FILE).exists());
        assert_eq!(run(2, false), Ok(42));

        // A name lookalike outside the worker boundary must still be fatal.
        let thread = std::thread::Builder::new()
            .name("neo-trial-0".into())
            .spawn(|| panic!("ordinary node failure"))
            .unwrap();
        assert!(thread.join().is_err());
        assert!(fatal.load(Ordering::Acquire));
        let original = std::fs::read(&latest).unwrap();
        assert_eq!(run(3, true), Err(TrialFailure::Busy));
        assert!(fatal.load(Ordering::Acquire));
        assert_eq!(std::fs::read(latest).unwrap(), original);
        println!("{DONE}");
    }

    #[test]
    fn breadcrumb_tracks_and_clears_per_thread() {
        let hash = UInt256::from([0xAB; 32]);
        let script = [0xCD; 32];
        {
            let _guard = BreadcrumbGuard::enter("mempool_restore", 42, Some(hash), Some(script));
            let crumb = global_breadcrumbs().get_current_thread().unwrap();
            assert_eq!(crumb.subsystem, "mempool_restore");
            assert_eq!(crumb.block_height, 42);
            assert_eq!(crumb.tx_hash, Some(hash.to_string()));
        }
        assert!(global_breadcrumbs().get_current_thread().is_none());
    }

    #[tokio::test]
    async fn reconcile_quarantines_poison_pill_and_archives_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let poison_tx = UInt256::from([0x19; 32]);
        let shared_script = [0x11];
        let poison_script = neo_system::mempool::script_sha256(&shared_script);
        let bundle = CrashForensicsBundle {
            timestamp_ms: unix_millis(),
            kind: "panic".to_owned(),
            message: "panic during verify password=topsecret".to_owned(),
            location: Some("mempool.rs:10:1".to_owned()),
            thread: "neo-node".to_owned(),
            block_height: 12,
            rss_mb: 512,
            in_flight: Some(InFlightBreadcrumb {
                subsystem: "mempool_restore".to_owned(),
                block_height: 12,
                tx_hash: Some(poison_tx.to_string()),
                script_hash: Some(neo_cryptography::Hex::encode(poison_script)),
                started_at_ms: unix_millis(),
            }),
            flight_dump_path: None,
        };
        write_crash_bundle(dir.path(), &bundle).unwrap();
        write_running_lock(dir.path(), 12);

        let system = NeoSystem::new(ProtocolSettings::default(), None, None).unwrap();
        let pm = reconcile_previous_boot(dir.path(), "memory", &system).expect("postmortem");
        assert_eq!(pm.kind, "panic");
        let firewall = system.tx_firewall();
        let now = unix_millis();
        assert!(
            firewall
                .check_script_invocation(&shared_script, now)
                .is_none()
        );
        let rules = firewall.snapshot_active(now);
        assert_eq!(rules.len(), 1);
        assert_eq!(
            pm.quarantined_targets,
            vec![rules[0].target_display.clone()]
        );
        assert!(!rules[0].reason.contains("topsecret"));
        assert!(!rules[0].block_rpc_invoke);
        assert_eq!(
            rules[0].expires_at_ms - rules[0].created_at_ms,
            POISON_PILL_TTL_MS
        );
        assert!(!firewall.is_tx_hash_blacklisted(&poison_tx, rules[0].expires_at_ms));
        assert!(
            system
                .tx_firewall()
                .is_tx_hash_blacklisted(&poison_tx, unix_millis())
        );
        assert!(!dir.path().join(CRASH_LATEST_FILE).exists());
        assert!(dir.path().join(CRASH_RECOVERED_FILE).exists());
        assert!(!pm.message.contains("topsecret"));

        // A different task, an unknown crash type, or an incomplete
        // breadcrumb must never fall back to a shared script rule.
        assert!(firewall.unblacklist(&rules[0].dimension));
        for (kind, subsystem, hash) in [
            ("panic", "mempool_restore", None),
            ("panic", "mempool_restore", Some("invalid".to_owned())),
            ("panic", "other", Some(poison_tx.to_string())),
            ("other", "mempool_restore", Some(poison_tx.to_string())),
        ] {
            let mut unrelated = bundle.clone();
            unrelated.kind = kind.to_owned();
            let crumb = unrelated.in_flight.as_mut().unwrap();
            crumb.subsystem = subsystem.to_owned();
            crumb.tx_hash = hash;
            write_crash_bundle(dir.path(), &unrelated).unwrap();
            let pm = reconcile_previous_boot(dir.path(), "memory", &system).unwrap();
            assert!(pm.quarantined_targets.is_empty());
            assert_eq!(firewall.active_count(), 0);
        }
        system.shutdown().await.unwrap();
    }

    #[cfg(not(feature = "ai-diagnostics"))]
    #[test]
    fn test_fallback_redact_all_occurrences() {
        let raw = "password=one foo token=two password=three,secret=four";
        let redacted = fallback_redact(raw);
        assert_eq!(
            redacted,
            "password=[REDACTED] foo token=[REDACTED] password=[REDACTED],secret=[REDACTED]"
        );
    }
}
