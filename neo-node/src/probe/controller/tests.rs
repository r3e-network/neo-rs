#![allow(dead_code, unused_imports)]
use super::runner::{
    LaunchError, ProcessOutput, RunCancellation, WORKER_LAUNCH_POLICY, WorkerHandlePolicy,
    restricted_worker_command,
};
#[cfg(windows)]
use super::runner::{WindowsJob, set_job_extended_limits};
use super::*;
use crate::probe::ai_agent::{
    AuthorizerMetadata, EvidenceAuthority, ProbeAction, ProbeBudget, ProbeBuild, ProbeContext,
    ProbeTransaction,
};
use crate::probe::containment::{
    ContainmentProperty, FixedProbeContainment, ProbeContainmentEvidence,
};
use crate::probe::{SnapshotEntry, SnapshotInput};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use tokio::sync::Notify;

#[derive(Clone)]
enum FakeBehavior {
    Output {
        bytes: Vec<u8>,
        stderr: Vec<u8>,
        success: bool,
    },
    Delay(Duration, Vec<u8>),
}

#[derive(Debug)]
struct FixedContextRechecker {
    height: u32,
    tip_hash: String,
}

impl ProbeContextRechecker for FixedContextRechecker {
    fn is_current(&self, job: &ProbeJob) -> bool {
        probe_context_matches(job, self.height, &self.tip_hash)
    }
}

fn matching_context_rechecker() -> Arc<dyn ProbeContextRechecker> {
    Arc::new(FixedContextRechecker {
        height: 30,
        tip_hash: "ab".repeat(32),
    })
}

struct ActiveGuard<'a> {
    launcher: &'a FakeLauncher,
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.launcher.active.fetch_sub(1, Ordering::SeqCst);
        self.launcher.reaped.fetch_add(1, Ordering::SeqCst);
    }
}

struct FakeLauncher {
    behaviors: Mutex<VecDeque<FakeBehavior>>,
    calls: AtomicUsize,
    active: AtomicUsize,
    max_active: AtomicUsize,
    reaped: AtomicUsize,
    started: Notify,
}

impl FakeLauncher {
    fn new(behaviors: impl IntoIterator<Item = FakeBehavior>) -> Arc<Self> {
        Arc::new(Self {
            behaviors: Mutex::new(behaviors.into_iter().collect()),
            calls: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            reaped: AtomicUsize::new(0),
            started: Notify::new(),
        })
    }

    async fn wait_for_calls(&self, expected: usize) {
        while self.calls.load(Ordering::SeqCst) < expected {
            self.started.notified().await;
        }
    }
}

#[async_trait]
impl ProcessLauncher for FakeLauncher {
    async fn run(
        &self,
        _executable: &Path,
        _stdin: Vec<u8>,
        replay_timeout: Duration,
        suite_deadline: Instant,
        _memory_limit_bytes: u64,
        _frame_limit_bytes: usize,
        cancellation: RunCancellation,
    ) -> Result<ProcessOutput, LaunchError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        self.started.notify_waiters();
        let _guard = ActiveGuard { launcher: self };
        let behavior = self
            .behaviors
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(FakeBehavior::Output {
                bytes: Vec::new(),
                stderr: Vec::new(),
                success: false,
            });
        let deadline = (Instant::now() + replay_timeout).min(suite_deadline);
        match behavior {
            FakeBehavior::Output {
                bytes,
                stderr,
                success,
            } => Ok(ProcessOutput {
                success,
                stdout: bytes,
                stderr,
            }),
            FakeBehavior::Delay(delay, bytes) => tokio::select! {
                biased;
                () = cancellation.controller.cancelled() => Err(LaunchError::Cancelled),
                () = cancellation.job.cancelled() => Err(LaunchError::Cancelled),
                () = tokio::time::sleep_until(deadline) => Err(LaunchError::Deadline),
                () = tokio::time::sleep(delay) => Ok(ProcessOutput {
                    success: true,
                    stdout: bytes,
                    stderr: Vec::new(),
                }),
            },
        }
    }
}

fn hash(bytes: &[u8]) -> String {
    neo_cryptography::Hex::encode(Sha256::digest(bytes).as_slice())
}

fn request(id: usize) -> ProbeRequestFrame {
    let bytes = format!("task-30-transaction-{id}").into_bytes();
    let job = ProbeJob::new(
        OperationId::new(format!("operation-30-{id}")).unwrap(),
        RunId::new(format!("run-{id}")).unwrap(),
        ProbeAction::TransactionPreflight,
        ProbeTransaction {
            transaction_hash: hash(&bytes),
            transaction_bytes: bytes,
        },
        ProbeContext {
            observed_height: 30,
            tip_hash: "ab".repeat(32),
            requested_at_unix_ms: 1_000,
            node_instance_id: "probe-controller-test".to_owned(),
        },
        ProbeBuild {
            binary_hash: "bc".repeat(32),
            version: "neo-probe-0.21.0".to_owned(),
        },
        ProbeBudget {
            max_duration_ms: 1_000,
            max_output_bytes: 4_096,
            max_observations: 8,
        },
        AuthorizerMetadata {
            evidence_id: format!("task-30-rule-{id}"),
            evidence_hash: "cd".repeat(32),
            authority: EvidenceAuthority::DeterministicRule,
            rule_version: "task-30-v1".to_owned(),
            authorized_at_unix_ms: 999,
        },
    )
    .unwrap();
    let snapshot = SnapshotInput::from_job(
        &job,
        vec![SnapshotEntry {
            // StorageKey-encoded key (i32-LE service id 29 + 3-byte
            // suffix), mirroring `StorageKey::new(29, vec![1, 2,
            // 3]).to_array()`: the real worker's `DetachedSnapshot`
            // rejects raw keys shorter than 4 bytes.
            key: vec![29, 0, 0, 0, 1, 2, 3],
            value: vec![4, 5, 6],
            constant: false,
        }],
    );
    ProbeRequestFrame::new(job, snapshot).unwrap()
}

fn outcome(request: &ProbeRequestFrame) -> ProbeOutcome {
    ProbeOutcome {
        schema_version: crate::probe::ai_agent::PROBE_SCHEMA_VERSION,
        operation_id: request.job.operation_id.clone(),
        run_id: request.job.run_id.clone(),
        action: request.job.action,
        job_hash: request.job.binding_hash().unwrap(),
        reported_authority: EvidenceAuthority::Observation,
        status: ProbeOutcomeStatus::Succeeded,
        started_at_unix_ms: unix_time_ms(),
        completed_at_unix_ms: unix_time_ms(),
        observations: BTreeMap::from([("preflight".to_owned(), json!({"accepted": true}))]),
    }
}

fn framed(request: &ProbeRequestFrame) -> Vec<u8> {
    encode_frame(&outcome(request)).unwrap()
}

fn output(bytes: Vec<u8>) -> FakeBehavior {
    FakeBehavior::Output {
        bytes,
        stderr: Vec::new(),
        success: true,
    }
}

fn setup(
    capacity: usize,
    behaviors: impl IntoIterator<Item = FakeBehavior>,
    replay_timeout: Duration,
) -> (
    TempDir,
    ProbeController,
    Arc<FakeLauncher>,
    Arc<DurableActionStore>,
) {
    let directory = tempfile::tempdir().unwrap();
    let log = Arc::new(DurableActionStore::open(directory.path().join("actions.jsonl")).unwrap());
    let launcher = FakeLauncher::new(behaviors);
    let executable = directory.path().join(if cfg!(windows) {
        "neo-probe.exe"
    } else {
        "neo-probe"
    });
    std::fs::write(&executable, b"trusted test worker").unwrap();
    let config = ProbeControllerConfig {
        executable,
        queue_capacity: capacity,
        concurrency: REQUIRED_CONCURRENCY,
        replay_timeout,
        suite_timeout: replay_timeout
            .saturating_mul(3)
            .min(Duration::from_millis(MAX_SUITE_TIMEOUT_MS)),
        memory_limit_bytes: REQUIRED_MEMORY_LIMIT_BYTES,
        frame_limit_bytes: MAX_FRAME_BYTES,
    };
    let capabilities = FixedProbeContainment(ProbeContainmentCapability::trusted_for_test(
        config.profile(),
    ));
    let controller = ProbeController::start_with_launcher(
        config,
        log.clone(),
        launcher.clone(),
        matching_context_rechecker(),
        &capabilities,
    )
    .unwrap();
    (directory, controller, launcher, log)
}

fn valid_test_config(directory: &TempDir) -> ProbeControllerConfig {
    let executable = directory.path().join(if cfg!(windows) {
        "neo-probe.exe"
    } else {
        "neo-probe"
    });
    std::fs::write(&executable, b"trusted test worker").unwrap();
    ProbeControllerConfig {
        executable,
        queue_capacity: MAX_QUEUE_CAPACITY,
        concurrency: REQUIRED_CONCURRENCY,
        replay_timeout: Duration::from_millis(MAX_RUN_TIMEOUT_MS),
        suite_timeout: Duration::from_millis(MAX_SUITE_TIMEOUT_MS),
        memory_limit_bytes: REQUIRED_MEMORY_LIMIT_BYTES,
        frame_limit_bytes: MAX_FRAME_BYTES,
    }
}

fn test_log(directory: &TempDir) -> Arc<DurableActionStore> {
    Arc::new(DurableActionStore::open(directory.path().join("actions.jsonl")).unwrap())
}

// ---------------------------------------------------------------------
// Task 44: real Windows Job Object containment. These tests exercise the
// actual platform boundary instead of the injected `FakeLauncher`.
// ---------------------------------------------------------------------

#[cfg(windows)]
fn cmd_exe() -> PathBuf {
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    PathBuf::from(system_root).join("System32").join("cmd.exe")
}

struct BlockingFakeLauncher {
    started: Arc<Notify>,
    release: tokio::sync::watch::Receiver<bool>,
    response: ProbeOutcome,
}

#[async_trait]
impl ProcessLauncher for BlockingFakeLauncher {
    async fn run(
        &self,
        _executable: &Path,
        _input: Vec<u8>,
        _replay_timeout: Duration,
        _suite_deadline: Instant,
        _memory_limit_bytes: u64,
        _frame_limit_bytes: usize,
        _cancellation: RunCancellation,
    ) -> Result<ProcessOutput, LaunchError> {
        self.started.notify_one();
        let mut rx = self.release.clone();
        let _ = rx.wait_for(|released| *released).await;
        Ok(ProcessOutput {
            success: true,
            stdout: encode_frame(&self.response).unwrap(),
            stderr: Vec::new(),
        })
    }
}

mod part_1;
mod part_2;
