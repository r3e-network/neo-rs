//! Bounded controller for isolated, deterministic `neo-probe` replays.

use crate::probe::ai_agent::{
    ActionBinding, AdmitOutcome, DiagnosticsSection, DurableActionStore, OperationId,
    OperationalAction, ProbeJob, ProbeOutcome, ProbeOutcomeStatus, ProbeResult,
    ProbeResultValidator, RunId, TrustedLocalDiagnosticsIdentity, unix_time_ms,
};
use crate::probe::containment::{
    MAX_QUEUE_CAPACITY, MAX_RUN_TIMEOUT_MS, MAX_SUITE_TIMEOUT_MS, NativeProbeContainment,
    ProbeContainmentCapability, ProbeContainmentCapabilityProvider, ProbeContainmentProfile,
    REQUIRED_CONCURRENCY, REQUIRED_MEMORY_LIMIT_BYTES,
};
use crate::probe::{MAX_FRAME_BYTES, ProbeBindings, ProbeRequestFrame, decode_frame, encode_frame};
use async_trait::async_trait;
use std::collections::{HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const MAX_STDERR_BYTES: usize = 64 * 1024;
const PROBE_RATE_WINDOW_MS: u64 = 60_000;
const PROBE_GLOBAL_RATE_LIMIT: usize = 6;
const PROBE_TRANSACTION_COOLDOWN_MS: u64 = 60_000;

/// Reason why a probe run produced an uncertain verdict instead of a verified result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeUncertainReason {
    /// The submission or controller was cancelled before completion.
    Cancelled,
    /// The controller shut down before the job could complete.
    ControllerClosed,
    /// The worker replay or overall suite exceeded its timeout deadline.
    DeadlineExceeded,
    /// Launching the restricted worker subprocess failed.
    SpawnFailed,
    /// Reading from or writing to the worker subprocess pipes failed.
    ProcessIo,
    /// The worker subprocess exited unsuccessfully.
    ProcessFailed,
    /// The worker subprocess hit an out-of-memory condition.
    OutOfMemory,
    /// Encoding a request frame or decoding a worker outcome frame failed.
    Protocol,
    /// The local diagnostics identity or cryptographic binding did not match.
    BindingMismatch,
    /// Two deterministic replay runs produced differing outcomes.
    ReplayMismatch,
    /// The worker returned a non-succeeded probe outcome status.
    WorkerRejected,
    /// The chain context became stale before execution started.
    ContextChanged,
    /// Recording action state in the durable action store failed.
    ActionStore,
}

/// Final outcome produced by the probe controller for a submitted job.
#[derive(Debug, Clone, PartialEq)]
pub enum ProbeVerdict {
    /// Double replay succeeded and produced a validated probe result.
    Completed(ProbeResult),
    /// Execution could not produce a trusted deterministic result.
    Uncertain(ProbeUncertainReason),
}

/// Result emitted for a completed or aborted probe submission.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeControllerResult {
    /// Identifier of the probe operation.
    pub operation_id: OperationId,
    /// Identifier of the specific probe run.
    pub run_id: RunId,
    /// Final controller verdict for the run.
    pub verdict: ProbeVerdict,
}

/// Errors returned when submitting a probe request to [`ProbeController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProbeSubmitError {
    /// The controller's bounded work queue is full.
    Full,
    /// The controller has shut down or its admission lock was poisoned.
    Closed,
    /// The request envelope failed pre-admission validation.
    Invalid,
    /// The global admission rate limit was exceeded.
    GlobalRateLimited,
    /// The same transaction is still within its per-transaction cooldown window.
    TransactionCooldown,
}

/// Handle to an admitted probe job that can be cancelled or awaited.
#[derive(Debug)]
pub struct ProbeSubmission {
    operation_id: OperationId,
    run_id: RunId,
    cancellation: CancellationToken,
    receiver: Option<oneshot::Receiver<ProbeControllerResult>>,
}

impl ProbeSubmission {
    /// Signals cancellation for this submitted probe job.
    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    /// Awaits the controller verdict for this submission, returning an uncertain result if dropped or closed.
    pub async fn wait(mut self) -> ProbeControllerResult {
        let fallback = || ProbeControllerResult {
            operation_id: self.operation_id.clone(),
            run_id: self.run_id.clone(),
            verdict: ProbeVerdict::Uncertain(ProbeUncertainReason::ControllerClosed),
        };
        let Some(receiver) = self.receiver.take() else {
            return fallback();
        };
        receiver.await.unwrap_or_else(|_| fallback())
    }
}

impl Drop for ProbeSubmission {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

#[derive(Debug)]
struct WorkItem {
    request: ProbeRequestFrame,
    cancellation: CancellationToken,
    result: oneshot::Sender<ProbeControllerResult>,
}

#[derive(Debug)]
struct ControllerInner {
    sender: mpsc::Sender<WorkItem>,
    completions: Mutex<Option<mpsc::Receiver<ProbeControllerResult>>>,
    shutdown: CancellationToken,
    admission: Mutex<ProbeAdmissionState>,
    frame_limit_bytes: usize,
}

impl Drop for ControllerInner {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// Bounded, rate-limited controller that executes deterministic double-replay probes.
#[derive(Debug, Clone)]
pub struct ProbeController {
    inner: Arc<ControllerInner>,
}

impl ProbeController {
    /// Validates containment capabilities and starts the background probe controller loop.
    pub fn start(
        config: ProbeControllerConfig,
        action_log: Arc<DurableActionStore>,
        context_rechecker: Arc<dyn ProbeContextRechecker>,
    ) -> Result<Self, ProbeStartupError> {
        Self::start_with_launcher(
            config,
            action_log,
            Arc::new(CommandProcessLauncher),
            context_rechecker,
            &NativeProbeContainment,
        )
    }

    fn start_with_launcher(
        config: ProbeControllerConfig,
        action_log: Arc<DurableActionStore>,
        launcher: Arc<dyn ProcessLauncher>,
        context_rechecker: Arc<dyn ProbeContextRechecker>,
        capabilities: &dyn ProbeContainmentCapabilityProvider,
    ) -> Result<Self, ProbeStartupError> {
        let config = validate_config_with_capability(config, capabilities)?;
        let (sender, receiver) = mpsc::channel(config.queue_capacity);
        let (completion_sender, completion_receiver) = mpsc::channel(config.queue_capacity);
        let shutdown = CancellationToken::new();
        let frame_limit_bytes = config.frame_limit_bytes;
        tokio::spawn(worker_loop(
            receiver,
            config,
            action_log,
            launcher,
            context_rechecker,
            completion_sender,
            shutdown.clone(),
        ));
        Ok(Self {
            inner: Arc::new(ControllerInner {
                sender,
                completions: Mutex::new(Some(completion_receiver)),
                shutdown,
                admission: Mutex::new(ProbeAdmissionState::default()),
                frame_limit_bytes,
            }),
        })
    }

    /// Validates, rate-limits, and enqueues a probe request frame without blocking.
    pub fn try_submit(
        &self,
        request: ProbeRequestFrame,
    ) -> Result<ProbeSubmission, ProbeSubmitError> {
        validate_request_envelope(&request, self.inner.frame_limit_bytes)
            .map_err(|()| ProbeSubmitError::Invalid)?;
        let permit = match self.inner.sender.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(())) => return Err(ProbeSubmitError::Full),
            Err(mpsc::error::TrySendError::Closed(())) => return Err(ProbeSubmitError::Closed),
        };
        match self
            .inner
            .admission
            .lock()
            .map_err(|_| ProbeSubmitError::Closed)?
            .admit(&request.job, unix_time_ms())
        {
            Ok(()) => {}
            Err(ProbeAdmissionError::GlobalRateLimited) => {
                return Err(ProbeSubmitError::GlobalRateLimited);
            }
            Err(ProbeAdmissionError::TransactionCooldown) => {
                return Err(ProbeSubmitError::TransactionCooldown);
            }
        }
        let operation_id = request.job.operation_id.clone();
        let run_id = request.job.run_id.clone();
        let cancellation = CancellationToken::new();
        let (result, receiver) = oneshot::channel();
        let item = WorkItem {
            request,
            cancellation: cancellation.clone(),
            result,
        };
        permit.send(item);
        Ok(ProbeSubmission {
            operation_id,
            run_id,
            cancellation,
            receiver: Some(receiver),
        })
    }

    /// Hands the bounded completion stream to exactly one runtime consumer.
    ///
    /// The receiver is handed out once; later callers get `None` so controller
    /// completions can never fan out to a second consumer.
    pub fn take_completions(&self) -> Option<mpsc::Receiver<ProbeControllerResult>> {
        self.inner
            .completions
            .lock()
            .ok()
            .and_then(|mut completions| completions.take())
    }
}

mod config;
mod runner;
mod worker;

pub use config::{
    ProbeAdmissionError, ProbeContextRechecker, ProbeControllerConfig, ProbeStartupError,
    probe_context_matches, validate_probe_startup,
};
use config::{ProbeAdmissionState, validate_config_with_capability};
use runner::{CommandProcessLauncher, ProcessLauncher};
use worker::{validate_request_envelope, worker_loop};

#[cfg(test)]
mod tests;
