//! Background task supervision for node-local startup services.
//!
//! Provides panic-catching, secret-scrubbed crash logging, liveness heartbeats,
//! and bounded exponential-backoff respawn for critical long-running node tasks.

use parking_lot::Mutex;
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{error, trace, warn};

/// Default grace period for node-local background tasks to exit.
pub(crate) const DEFAULT_BACKGROUND_TASK_SHUTDOWN: Duration = Duration::from_secs(12);

/// Maximum panic/error message length retained in supervisor status.
const MAX_TASK_ERROR_LEN: usize = 256;

/// Restart policy for a supervised background service.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TaskRestartPolicy {
    /// Maximum unexpected restarts allowed within `window` before circuit-breaking.
    pub(crate) max_restarts_in_window: u32,
    /// Rolling window for counting restart frequency.
    pub(crate) window: Duration,
    /// Delay before the first respawn attempt.
    pub(crate) initial_backoff: Duration,
    /// Maximum exponential backoff delay.
    pub(crate) max_backoff: Duration,
    /// If `true`, tripping the circuit breaker invokes the fatal health callback.
    pub(crate) critical: bool,
}

impl Default for TaskRestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts_in_window: 10,
            window: Duration::from_secs(300),
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(5),
            critical: false,
        }
    }
}

/// Lifecycle state of a tracked background task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskState {
    Starting,
    Running,
    BackingOff,
    Stopped,
    CircuitBroken,
}

/// Point-in-time health snapshot of one supervised background task.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct TaskSupervisorStatus {
    pub(crate) name: String,
    pub(crate) state: TaskState,
    pub(crate) restarts: u64,
    pub(crate) panics: u64,
    pub(crate) last_heartbeat_ms: u64,
    pub(crate) last_error: Option<String>,
    pub(crate) circuit_broken: bool,
    pub(crate) critical: bool,
}

/// Callback invoked when a supervised or tracked task panics or trips its circuit breaker.
pub(crate) type TaskEventCallback = Arc<dyn Fn(&str, &str, u32) + Send + Sync>;

/// Callback invoked when a `critical` supervised task trips its circuit breaker.
pub(crate) type FatalCallback = Arc<dyn Fn(&str, &str) + Send + Sync>;

#[derive(Debug)]
struct TaskEntry {
    state: TaskState,
    restarts: AtomicU64,
    panics: AtomicU64,
    last_heartbeat_ms: AtomicU64,
    last_error: Option<String>,
    circuit_broken: bool,
    critical: bool,
    recent_restarts: VecDeque<Instant>,
}

/// Shared registry exposing live keep-alive supervisor status across all node tasks.
#[derive(Default)]
pub(crate) struct TaskHealthRegistry {
    entries: Mutex<BTreeMap<&'static str, TaskEntry>>,
    unhealthy_count: AtomicU32,
    total_restarts: AtomicU64,
    on_crash: Mutex<Option<TaskEventCallback>>,
    on_fatal: Mutex<Option<FatalCallback>>,
}

impl std::fmt::Debug for TaskHealthRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskHealthRegistry")
            .field("tasks", &self.entries.lock().len())
            .field(
                "total_restarts",
                &self.total_restarts.load(Ordering::Acquire),
            )
            .field("unhealthy", &self.unhealthy_count.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl TaskHealthRegistry {
    /// Registers a callback invoked whenever a tracked task panics or exits unexpectedly.
    #[allow(dead_code)]
    pub(crate) fn set_crash_callback(&self, cb: TaskEventCallback) {
        *self.on_crash.lock() = Some(cb);
    }

    /// Registers a callback invoked when a critical task trips its restart circuit breaker.
    pub(crate) fn set_fatal_callback(&self, cb: FatalCallback) {
        *self.on_fatal.lock() = Some(cb);
    }

    /// Fixed-size progress for a known task, without names or error messages.
    #[cfg(all(feature = "mcp", feature = "admin"))]
    pub(crate) fn task_progress(&self, name: &str) -> Option<(TaskState, u64, u64)> {
        let entries = self.entries.lock();
        let task = entries.get(name)?;
        Some((
            task.state,
            task.restarts.load(Ordering::Acquire),
            task.last_heartbeat_ms.load(Ordering::Acquire),
        ))
    }

    /// Returns a snapshot of every registered background task.
    pub(crate) fn snapshot(&self) -> Vec<TaskSupervisorStatus> {
        self.entries
            .lock()
            .iter()
            .map(|(name, entry)| TaskSupervisorStatus {
                name: (*name).to_owned(),
                state: entry.state,
                restarts: entry.restarts.load(Ordering::Acquire),
                panics: entry.panics.load(Ordering::Acquire),
                last_heartbeat_ms: entry.last_heartbeat_ms.load(Ordering::Acquire),
                last_error: entry.last_error.clone(),
                circuit_broken: entry.circuit_broken,
                critical: entry.critical,
            })
            .collect()
    }

    /// Returns `(unhealthy_tasks, total_restarts)` without allocating.
    #[allow(dead_code)]
    pub(crate) fn summary(&self) -> (u32, u64) {
        (
            self.unhealthy_count.load(Ordering::Acquire),
            self.total_restarts.load(Ordering::Acquire),
        )
    }

    fn ensure_entry(&self, name: &'static str, critical: bool) {
        let now_ms = neo_primitives::time_provider::unix_millis();
        let mut guard = self.entries.lock();
        guard.entry(name).or_insert_with(|| TaskEntry {
            state: TaskState::Starting,
            restarts: AtomicU64::new(0),
            panics: AtomicU64::new(0),
            last_heartbeat_ms: AtomicU64::new(now_ms),
            last_error: None,
            circuit_broken: false,
            critical,
            recent_restarts: VecDeque::new(),
        });
    }

    fn mark_running(&self, name: &'static str) {
        let now_ms = neo_primitives::time_provider::unix_millis();
        let mut guard = self.entries.lock();
        if let Some(entry) = guard.get_mut(name) {
            entry.state = TaskState::Running;
            entry.last_heartbeat_ms.store(now_ms, Ordering::Release);
        }
        self.recompute_unhealthy_locked(&guard);
    }

    fn beat(&self, name: &'static str) {
        let now_ms = neo_primitives::time_provider::unix_millis();
        if let Some(entry) = self.entries.lock().get(name) {
            entry.last_heartbeat_ms.store(now_ms, Ordering::Release);
        }
    }

    fn mark_stopped(&self, name: &'static str) {
        let mut guard = self.entries.lock();
        if let Some(entry) = guard.get_mut(name)
            && !entry.circuit_broken
        {
            entry.state = TaskState::Stopped;
        }
        self.recompute_unhealthy_locked(&guard);
    }

    fn record_failure(
        &self,
        name: &'static str,
        panicked: bool,
        reason: &str,
        policy: Option<TaskRestartPolicy>,
    ) -> (bool, u32) {
        let scrubbed = scrub_task_error(reason);
        let now = Instant::now();
        let mut trip_circuit = false;
        let mut window_restarts = 0u32;
        let critical;
        {
            let mut guard = self.entries.lock();
            let entry = guard.entry(name).or_insert_with(|| TaskEntry {
                state: TaskState::BackingOff,
                restarts: AtomicU64::new(0),
                panics: AtomicU64::new(0),
                last_heartbeat_ms: AtomicU64::new(neo_primitives::time_provider::unix_millis()),
                last_error: None,
                circuit_broken: false,
                critical: policy.is_some_and(|p| p.critical),
                recent_restarts: VecDeque::new(),
            });
            if panicked {
                entry.panics.fetch_add(1, Ordering::AcqRel);
            }
            entry.last_error = Some(scrubbed.clone());
            critical = entry.critical;
            if let Some(p) = policy {
                while entry
                    .recent_restarts
                    .front()
                    .is_some_and(|t| now.saturating_duration_since(*t) > p.window)
                {
                    entry.recent_restarts.pop_front();
                }
                entry.recent_restarts.push_back(now);
                window_restarts = u32::try_from(entry.recent_restarts.len()).unwrap_or(u32::MAX);
                if window_restarts > p.max_restarts_in_window {
                    entry.circuit_broken = true;
                    entry.state = TaskState::CircuitBroken;
                    trip_circuit = true;
                } else {
                    entry.restarts.fetch_add(1, Ordering::AcqRel);
                    self.total_restarts.fetch_add(1, Ordering::AcqRel);
                    entry.state = TaskState::BackingOff;
                }
            } else {
                entry.state = TaskState::Stopped;
            }
            self.recompute_unhealthy_locked(&guard);
        }

        if let Some(cb) = self.on_crash.lock().clone() {
            cb(name, &scrubbed, window_restarts);
        }
        if trip_circuit
            && critical
            && let Some(cb) = self.on_fatal.lock().clone()
        {
            cb(name, &scrubbed);
        }
        (trip_circuit, window_restarts)
    }

    fn recompute_unhealthy_locked(&self, guard: &BTreeMap<&'static str, TaskEntry>) {
        let count = guard
            .values()
            .filter(|e| e.circuit_broken || matches!(e.state, TaskState::BackingOff))
            .count();
        self.unhealthy_count
            .store(u32::try_from(count).unwrap_or(u32::MAX), Ordering::Release);
    }
}

/// Lightweight heartbeat handle passed to supervised tasks.
#[derive(Clone, Debug)]
pub(crate) struct TaskHeartbeatHandle {
    name: &'static str,
    registry: Arc<TaskHealthRegistry>,
}

impl TaskHeartbeatHandle {
    /// Updates the liveness timestamp for this task.
    pub(crate) fn beat(&self) {
        self.registry.beat(self.name);
    }
}

/// Zero-unsafe future wrapper that converts poll-time panics into `Err(panic_message)`.
struct CatchUnwindFuture<F> {
    inner: Pin<Box<F>>,
}

impl<F> CatchUnwindFuture<F> {
    fn new(inner: F) -> Self {
        Self {
            inner: Box::pin(inner),
        }
    }
}

impl<F: Future> Future for CatchUnwindFuture<F> {
    type Output = Result<F::Output, String>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match catch_unwind(AssertUnwindSafe(|| self.inner.as_mut().poll(cx))) {
            Ok(Poll::Ready(val)) => Poll::Ready(Ok(val)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(payload) => Poll::Ready(Err(extract_panic_message(payload))),
        }
    }
}

fn extract_panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

fn scrub_task_error(raw: &str) -> String {
    #[cfg(feature = "ai-diagnostics")]
    let scrubbed = neo_probe::ai_agent::redact_secrets_in_text(raw);
    #[cfg(not(feature = "ai-diagnostics"))]
    let scrubbed = raw.to_owned();
    if scrubbed.len() > MAX_TASK_ERROR_LEN {
        let mut end = MAX_TASK_ERROR_LEN;
        while end > 0 && !scrubbed.is_char_boundary(end) {
            end -= 1;
        }
        scrubbed[..end].to_owned()
    } else {
        scrubbed
    }
}

/// Tracks node-local background tasks, provides cooperative shutdown, and supervises keep-alive.
#[derive(Clone, Debug, Default)]
pub(crate) struct BackgroundTasks {
    cancellation: CancellationToken,
    tracker: TaskTracker,
    health: Arc<TaskHealthRegistry>,
}

impl BackgroundTasks {
    /// Creates an empty task set.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Returns a clone of the shutdown token for a tracked task.
    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    /// Returns the shared keep-alive supervisor health registry.
    pub(crate) fn health_registry(&self) -> Arc<TaskHealthRegistry> {
        Arc::clone(&self.health)
    }

    /// Spawns and tracks a named background task with panic containment and logging.
    pub(crate) fn spawn<F>(&self, name: &'static str, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let health = Arc::clone(&self.health);
        health.ensure_entry(name, false);
        self.tracker.spawn(async move {
            health.mark_running(name);
            match CatchUnwindFuture::new(future).await {
                Ok(()) => {
                    health.mark_stopped(name);
                    trace!(target: "neo", task = name, "background task stopped");
                }
                Err(panic_msg) => {
                    let scrubbed = scrub_task_error(&panic_msg);
                    error!(
                        target: "neo",
                        task = name,
                        error = %scrubbed,
                        "background task panicked"
                    );
                    let _ = health.record_failure(name, true, &scrubbed, None);
                }
            }
        });
    }

    /// Spawns a supervised background task that automatically catches panics or
    /// unexpected early exits and respawns with bounded exponential backoff.
    pub(crate) fn spawn_supervised<F, Fut>(
        &self,
        name: &'static str,
        policy: TaskRestartPolicy,
        factory: F,
    ) where
        F: Fn(CancellationToken, TaskHeartbeatHandle) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let cancel = self.cancellation.clone();
        let health = Arc::clone(&self.health);
        health.ensure_entry(name, policy.critical);
        let heartbeat = TaskHeartbeatHandle {
            name,
            registry: Arc::clone(&health),
        };
        let factory = Arc::new(factory);
        self.tracker.spawn(async move {
            let mut backoff = policy.initial_backoff;
            loop {
                if cancel.is_cancelled() {
                    health.mark_stopped(name);
                    return;
                }
                health.mark_running(name);
                let run_started = Instant::now();
                let outcome =
                    CatchUnwindFuture::new(factory(cancel.clone(), heartbeat.clone())).await;
                if cancel.is_cancelled() {
                    health.mark_stopped(name);
                    trace!(target: "neo", task = name, "supervised task stopped on shutdown");
                    return;
                }
                let (panicked, reason) = match outcome {
                    Ok(()) => (false, "task exited unexpectedly before shutdown".to_owned()),
                    Err(msg) => (true, msg),
                };
                if run_started.elapsed() >= Duration::from_secs(60) {
                    backoff = policy.initial_backoff;
                }
                let (tripped, attempt) =
                    health.record_failure(name, panicked, &reason, Some(policy));
                if tripped {
                    error!(
                        target: "neo",
                        task = name,
                        attempts = attempt,
                        critical = policy.critical,
                        reason = %scrub_task_error(&reason),
                        "supervised task tripped restart circuit breaker"
                    );
                    return;
                }
                warn!(
                    target: "neo",
                    task = name,
                    panicked,
                    attempt,
                    backoff_ms = backoff.as_millis() as u64,
                    reason = %scrub_task_error(&reason),
                    "supervised task restarting after failure"
                );
                tokio::select! {
                    () = cancel.cancelled() => {
                        health.mark_stopped(name);
                        return;
                    }
                    () = tokio::time::sleep(backoff) => {}
                }
                backoff = backoff.saturating_mul(2).min(policy.max_backoff);
            }
        });
    }

    /// Cancels all tracked tasks and waits for them to exit.
    pub(crate) async fn shutdown(&self, timeout: Duration) -> bool {
        self.cancellation.cancel();
        self.tracker.close();
        tokio::time::timeout(timeout, self.tracker.wait())
            .await
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn shutdown_cancels_and_waits_for_tasks() {
        let tasks = BackgroundTasks::new();
        let shutdown = tasks.cancellation_token();
        let (stopped_tx, stopped_rx) = oneshot::channel();

        tasks.spawn("test task", async move {
            shutdown.cancelled().await;
            let _ = stopped_tx.send(());
        });

        assert!(tasks.shutdown(Duration::from_secs(1)).await);
        stopped_rx.await.expect("tracked task should stop");
    }

    #[tokio::test]
    async fn supervised_task_respawns_after_panic_and_scrubs_secrets() {
        let tasks = BackgroundTasks::new();
        let attempts = Arc::new(AtomicU32::new(0));
        let recovered = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = oneshot::channel();
        let done_tx = Arc::new(Mutex::new(Some(done_tx)));

        let captured_err = Arc::new(Mutex::new(None::<String>));
        let captured_err_cb = Arc::clone(&captured_err);
        tasks
            .health_registry()
            .set_crash_callback(Arc::new(move |_name, err, _count| {
                *captured_err_cb.lock() = Some(err.to_owned());
            }));

        let attempts_f = Arc::clone(&attempts);
        let recovered_f = Arc::clone(&recovered);
        let done_tx_f = Arc::clone(&done_tx);
        tasks.spawn_supervised(
            "flaky-worker",
            TaskRestartPolicy {
                max_restarts_in_window: 3,
                window: Duration::from_secs(30),
                initial_backoff: Duration::from_millis(10),
                max_backoff: Duration::from_millis(40),
                critical: false,
            },
            move |cancel, hb| {
                let attempt = attempts_f.fetch_add(1, Ordering::AcqRel);
                let recovered_f = Arc::clone(&recovered_f);
                let done_tx_f = Arc::clone(&done_tx_f);
                async move {
                    assert_ne!(attempt, 0, "boom token=supersecret123");
                    hb.beat();
                    recovered_f.store(true, Ordering::Release);
                    if let Some(tx) = done_tx_f.lock().take() {
                        let _ = tx.send(());
                    }
                    cancel.cancelled().await;
                }
            },
        );

        tokio::time::timeout(Duration::from_secs(2), done_rx)
            .await
            .expect("supervised task should respawn")
            .expect("done signal");
        assert!(recovered.load(Ordering::Acquire));
        assert!(attempts.load(Ordering::Acquire) >= 2);
        let snap = tasks.health_registry().snapshot();
        let entry = snap.iter().find(|s| s.name == "flaky-worker").unwrap();
        assert_eq!(entry.panics, 1);
        assert_eq!(entry.restarts, 1);
        #[cfg(feature = "ai-diagnostics")]
        {
            let err = captured_err.lock().clone().unwrap_or_default();
            assert!(!err.contains("supersecret123"), "secret leaked: {err}");
        }
        assert!(tasks.shutdown(Duration::from_secs(1)).await);
    }

    #[tokio::test]
    async fn supervised_task_trips_circuit_breaker_and_triggers_fatal() {
        let tasks = BackgroundTasks::new();
        let fatal_called = Arc::new(AtomicBool::new(false));
        let fatal_cb = Arc::clone(&fatal_called);
        let (fatal_tx, fatal_rx) = oneshot::channel();
        let fatal_tx = Arc::new(Mutex::new(Some(fatal_tx)));
        tasks
            .health_registry()
            .set_fatal_callback(Arc::new(move |_name, _err| {
                fatal_cb.store(true, Ordering::Release);
                if let Some(tx) = fatal_tx.lock().take() {
                    let _ = tx.send(());
                }
            }));

        tasks.spawn_supervised(
            "always-failing",
            TaskRestartPolicy {
                max_restarts_in_window: 2,
                window: Duration::from_secs(30),
                initial_backoff: Duration::from_millis(5),
                max_backoff: Duration::from_millis(10),
                critical: true,
            },
            |_cancel, _hb| async move {
                panic!("fatal crash");
            },
        );

        tokio::time::timeout(Duration::from_secs(2), fatal_rx)
            .await
            .expect("circuit breaker should fire fatal callback")
            .expect("fatal signal");
        assert!(fatal_called.load(Ordering::Acquire));
        let snap = tasks.health_registry().snapshot();
        let entry = snap.iter().find(|s| s.name == "always-failing").unwrap();
        assert!(entry.circuit_broken);
        assert_eq!(entry.state, TaskState::CircuitBroken);
        assert!(tasks.shutdown(Duration::from_secs(1)).await);
    }
}
