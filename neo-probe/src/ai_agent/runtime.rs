//! Capability-limited diagnostics runtime with reverse-injected host capabilities.

use crate::ai_agent::store_files::hex_sha256;
use crate::ai_agent::store_files::{unix_time_ms, valid_hash};
use crate::ai_agent::{
    ActionBinding, ActionState, AdmitOutcome, AnthropicProvider, AuditEventKind, AuditInput,
    AuditLog, AuthorizerMetadata, DiagnosisValidator, DiagnosticAgent, DiagnosticsSection,
    DurableActionStore, EvidenceAuthority, EvidenceBundle, EvidenceExporter, EvidenceItem,
    EvidenceKind, EvidenceReceiver, EvidenceRecord, EvidenceSource, ExportResult, FileAuditLog,
    HttpProviderConfig, MemoryAuditLog, ModelProvider, ModelProviderSection, ModelRequest,
    ModelResponse, OllamaProvider, OpenAiCompatibleProvider, OperationId, OperationalAction,
    OperationalActionRequest, OperationalDecision, OperationalPolicy, OperationalPolicyConfig,
    OperationalSafetyState, PROBE_ACTION_CATALOG, PROBE_DETERMINISTIC_RULE_VERSION, ProbeAction,
    ProbeBudget, ProbeBuild, ProbeContext, ProbeDeterministicRule, ProbeJob, ProbeResult,
    ProbeRuleFindingKind, ProbeTransaction, ProviderError, ProviderKind, RunId, SenderBurst,
    StallDetector, StallPolicy,
};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

/// Current schema version for canonical transaction execution observation records.
pub const TRANSACTION_EXECUTION_OBSERVATION_SCHEMA_VERSION: u16 = 1;
/// Deterministic rule version identifying canonical transaction execution observations.
pub const TRANSACTION_EXECUTION_OBSERVATION_RULE_VERSION: &str =
    "canonical-transaction-execution-v1";

/// Display and canonical byte-order hex representations of a block hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainBlockHash {
    /// Human-readable display hex string (for example, `0x`-prefixed big-endian).
    pub display: String,
    /// Canonical little-endian hex representation used for deterministic hashing.
    pub canonical: String,
}

/// Snapshot of connected peer count and highest advertised peer block height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerObservation {
    /// Number of currently connected network peers.
    pub connected_peers: u64,
    /// Maximum block height advertised across connected peers.
    pub max_peer_height: u64,
}

/// Counts and heights must come from a single successful read. A disconnected
/// sample has a known count, but no advertised chain height.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PeerSample {
    pub(crate) connected_peers: u32,
    pub(crate) max_peer_height: Option<u32>,
    observed_at_unix_ms: u64,
}

impl PeerSample {
    pub(crate) fn checked(peers: PeerObservation, at: u64) -> Option<Self> {
        let connected_peers = u32::try_from(peers.connected_peers).ok()?;
        let height = u32::try_from(peers.max_peer_height).ok()?;
        Some(Self {
            connected_peers,
            max_peer_height: (connected_peers > 0).then_some(height),
            observed_at_unix_ms: at,
        })
    }
}

fn add_peer_evidence(
    fields: &mut BTreeMap<String, Value>,
    peers: Option<PeerSample>,
    local_height: Option<u32>,
) {
    // Discard any caller-provided values for fields owned by the sampler.
    for name in [
        "connected_peers",
        "peer_observed_at_unix_ms",
        "max_peer_height",
        "network_height",
    ] {
        fields.remove(name);
    }
    fields.insert(
        "peer_observation_available".to_string(),
        json!(peers.is_some()),
    );
    if let Some(peers) = peers {
        fields.insert("connected_peers".to_string(), json!(peers.connected_peers));
        fields.insert(
            "peer_observed_at_unix_ms".to_string(),
            json!(peers.observed_at_unix_ms),
        );
        if let Some(height) = peers.max_peer_height {
            fields.insert("max_peer_height".to_string(), json!(height));
            if let Some(local) = local_height {
                fields.insert("network_height".to_string(), json!(local.max(height)));
            }
        }
    }
}

fn is_fresh(observed: u64, now: u64, ttl: u64) -> bool {
    now.checked_sub(observed).is_some_and(|age| age <= ttl)
}

/// Raw unsigned transaction bytes paired with their canonical hex hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsignedTransaction {
    /// Serialized unsigned transaction bytes.
    pub bytes: Vec<u8>,
    /// Canonical hex-encoded transaction hash.
    pub hash_hex: String,
}

/// Deterministic summary of a single transaction execution observed by the node runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionObservation {
    /// Canonical hex-encoded hash of the executed transaction.
    pub transaction_hash: String,
    /// Height of the block in which execution occurred.
    pub block_height: u32,
    /// Hash of the block in which execution occurred.
    pub block_hash: String,
    /// Execution stage label (for example, `"application"`).
    pub execution_stage: String,
    /// Resulting VM state string (for example, `"HALT"` or `"FAULT"`).
    pub vm_state: String,
    /// Normalized exception category label.
    pub exception_category: String,
    /// Total GAS consumed by execution.
    pub gas_consumed: i64,
    /// Execution observation schema version.
    pub schema_version: u16,
    /// Rule version producing this execution observation.
    pub rule_version: &'static str,
    /// Unix timestamp in milliseconds when execution was observed.
    pub observed_at_unix_ms: u64,
}

/// Configuration binding for an active restricted probe worker session.
#[derive(Debug, Clone)]
pub struct ProbeSessionConfig {
    /// Timeout in milliseconds enforced per probe replay.
    pub replay_timeout_ms: u64,
    /// Maximum IPC frame size in bytes between node and probe worker.
    pub frame_limit_bytes: usize,
    /// Expected SHA-256 hash of the probe worker binary.
    pub worker_binary_hash: String,
}

/// Completion notification emitted by the restricted probe host for an admitted job.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeCompletion {
    /// Operation identifier matching the submitted [`ProbeJob`].
    pub operation_id: OperationId,
    /// Run identifier matching the submitted [`ProbeJob`].
    pub run_id: RunId,
    /// Parent-validated probe result on double-replay success, or `None` on failure.
    pub result: Option<ProbeResult>,
}

/// One admission the mempool refused after the sender's witnesses verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionVerdict {
    /// Account that signed the refused transaction.
    pub sender: String,
    /// Hex-encoded hash of the refused transaction.
    pub transaction_hash: String,
    /// Name of the mempool verdict.
    pub verdict: &'static str,
}

/// Request to exclude one sender's pooled transactions from local proposals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderQuarantine {
    /// Account address whose pooled transactions are to be excluded.
    pub sender: String,
    /// Maximum number of pooled transactions to label per finding.
    pub limit: usize,
    /// Supporting deterministic rule evidence identifiers.
    pub evidence_refs: Vec<String>,
    /// Human-readable reason or context attached to the quarantine label.
    pub context: String,
    /// Deterministic rule version authorizing the sender quarantine.
    pub rule_version: String,
    /// Quarantine episode lifetime in milliseconds.
    pub ttl_ms: u64,
}

/// One quarantine episode the mempool ended by expiry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuarantineExpiryReview {
    /// Hex-encoded hash of the transaction whose quarantine expired.
    pub transaction_hash: String,
    /// Deterministic rule version recorded on the expired quarantine episode.
    pub rule_version: String,
}

/// Error returned when submitting a [`ProbeJob`] to [`ProbeControl`] fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeSubmissionError;

/// Non-blocking submission handle for an active restricted probe worker.
pub trait ProbeControl: Send + Sync {
    /// Attempts to enqueue `job` for isolated double-replay execution.
    fn try_submit(&self, job: ProbeJob) -> Result<(), ProbeSubmissionError>;
}

/// Active restricted probe worker session returned by [`ProbeHost::start`].
pub struct ProbeSession {
    /// Non-blocking submission handle for the running probe worker.
    pub control: Arc<dyn ProbeControl>,
    /// Validated configuration bound to the running probe worker.
    pub config: ProbeSessionConfig,
}

impl std::fmt::Debug for ProbeSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeSession")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// Result of attempting to submit diagnostic evidence into the runtime queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceSubmitResult {
    /// Diagnostics runtime is disabled; evidence was ignored.
    Disabled,
    /// Evidence record was accepted onto the bounded worker queue.
    Enqueued,
    /// Bounded worker queue was full; evidence was dropped.
    DroppedFull,
    /// Worker queue receiver was closed; evidence was dropped.
    DroppedClosed,
    /// Evidence fields or metadata failed validation.
    Invalid,
}

/// Result of evaluating and optionally applying an [`OperationalActionRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionResult {
    /// Action was authorized, audited, and executed on the node runtime.
    Executed,
    /// Action was authorized by evidence, but skipped because `observe_only` is enabled.
    Observed,
    /// Policy or evidence validation rejected the action with the given decision.
    Rejected(OperationalDecision),
    /// Requested action is not supported on this runtime action path.
    Unsupported,
    /// Target identifier could not be resolved or validated for the action.
    InvalidTarget,
    /// Audit logging, durable store persistence, or host execution failed.
    Failed,
}

/// Capability-limited AI diagnostics runtime handle shared across node subsystems.
#[derive(Debug, Clone)]
pub struct AiAgentRuntime {
    #[doc(hidden)]
    pub inner: Arc<RuntimeInner>,
}

#[doc(hidden)]
pub fn advance_last_progress(last_progress: &AtomicU64, observed_at_unix_ms: u64) {
    last_progress.fetch_max(observed_at_unix_ms, Ordering::AcqRel);
}

async fn probe_completion_recv(
    completions: &mut Option<mpsc::Receiver<ProbeCompletion>>,
) -> Option<ProbeCompletion> {
    match completions.as_mut() {
        Some(receiver) => receiver.recv().await,
        // A permanently pending future keeps this select arm dormant when no
        // restricted probe controller was started.
        None => std::future::pending().await,
    }
}

async fn admission_burst_recv(receiver: &mut mpsc::Receiver<(SenderBurst, u64)>) -> WorkerEvent {
    receiver
        .recv()
        .await
        .map_or(WorkerEvent::Closed, |(burst, observed_at)| {
            WorkerEvent::Input(WorkerInput::AdmissionBurst(burst, observed_at))
        })
}

#[doc(hidden)]
pub async fn receive_worker_event(
    receiver: &mut EvidenceReceiver,
    execution_receiver: &mut mpsc::Receiver<ExecutionObservation>,
    probe_completions: &mut Option<mpsc::Receiver<ProbeCompletion>>,
    admission_bursts: &mut mpsc::Receiver<(SenderBurst, u64)>,
    restart: &Notify,
    prefer_evidence: bool,
) -> WorkerEvent {
    if prefer_evidence {
        tokio::select! {
            biased;
            () = restart.notified() => WorkerEvent::Restart,
            probe = probe_completion_recv(probe_completions) => match probe {
                Some(result) => WorkerEvent::Input(WorkerInput::ProbeCompletion(result)),
                None => WorkerEvent::ProbeCompletionsClosed,
            },
            burst = admission_burst_recv(admission_bursts) => burst,
            record = receiver.recv() => record
                .map(WorkerInput::Evidence)
                .map_or(WorkerEvent::Closed, WorkerEvent::Input),
            observation = execution_receiver.recv() => observation
                .map(WorkerInput::Execution)
                .map_or(WorkerEvent::Closed, WorkerEvent::Input),
        }
    } else {
        tokio::select! {
            biased;
            () = restart.notified() => WorkerEvent::Restart,
            probe = probe_completion_recv(probe_completions) => match probe {
                Some(result) => WorkerEvent::Input(WorkerInput::ProbeCompletion(result)),
                None => WorkerEvent::ProbeCompletionsClosed,
            },
            burst = admission_burst_recv(admission_bursts) => burst,
            observation = execution_receiver.recv() => observation
                .map(WorkerInput::Execution)
                .map_or(WorkerEvent::Closed, WorkerEvent::Input),
            record = receiver.recv() => record
                .map(WorkerInput::Evidence)
                .map_or(WorkerEvent::Closed, WorkerEvent::Input),
        }
    }
}

#[doc(hidden)]
pub fn action_request(
    action: OperationalAction,
    target: Option<String>,
    record: &EvidenceRecord,
) -> OperationalActionRequest {
    OperationalActionRequest {
        action,
        target,
        evidence: vec![crate::ai_agent::ActionEvidence {
            id: record.id.clone(),
            content_hash: record.content_hash.clone(),
            authority: record.authority,
        }],
        model_recommended: false,
    }
}

fn is_on_demand(item: &EvidenceItem) -> bool {
    item.fields().get("on_demand").and_then(Value::as_bool) == Some(true)
}

fn consensus_observation(
    item: &EvidenceItem,
    now: u64,
) -> Option<crate::ai_agent::ConsensusObservation> {
    let fields = item.fields();
    let local_height = fields
        .get("local_height")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())?;
    if local_height != item.observed_height {
        return None;
    }
    Some(crate::ai_agent::ConsensusObservation {
        local_height,
        network_height: fields
            .get("network_height")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok()),
        max_peer_height: fields
            .get("max_peer_height")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok()),
        last_progress_unix_ms: fields
            .get("last_progress_unix_ms")
            .and_then(Value::as_u64)?,
        observed_at_unix_ms: now,
        view_number: fields
            .get("view")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(0),
        connected_peers: fields
            .get("connected_peers")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(0),
        active_validators: fields
            .get("active_validators")
            .and_then(Value::as_u64)
            .and_then(|value| u16::try_from(value).ok())?,
        expected_validators: fields
            .get("expected_validators")
            .and_then(Value::as_u64)
            .and_then(|value| u16::try_from(value).ok())?,
    })
}

fn decision_code(decision: OperationalDecision) -> &'static str {
    match decision {
        OperationalDecision::Execute => "execute",
        OperationalDecision::ObserveOnly => "observe_only",
        OperationalDecision::Disabled => "disabled",
        OperationalDecision::Killed => "killed",
        OperationalDecision::MissingDeterministicEvidence => "missing_deterministic_evidence",
        OperationalDecision::InvalidEvidence => "invalid_evidence",
        OperationalDecision::StaleEvidence => "stale_evidence",
        OperationalDecision::EvidenceTargetMismatch => "evidence_target_mismatch",
        OperationalDecision::EvidenceRuleMismatch => "evidence_rule_mismatch",
        OperationalDecision::MissingTarget => "missing_target",
        OperationalDecision::TransactionQuarantineDisabled => "transaction_quarantine_disabled",
        OperationalDecision::MissingProbeRuleFinding => "missing_probe_rule_finding",
        OperationalDecision::ModelInfluencedQuarantine => "model_influenced_quarantine",
        OperationalDecision::ConsensusRestartDisabled => "consensus_restart_disabled",
        OperationalDecision::UnpersistedCommit => "unpersisted_commit",
        OperationalDecision::PeerQuarantineDisabled => "peer_quarantine_disabled",
        OperationalDecision::RpcShieldDisabled => "rpc_shield_disabled",
        OperationalDecision::MempoolFeeTuningDisabled => "mempool_fee_tuning_disabled",
        OperationalDecision::TxBlacklistDisabled => "tx_blacklist_disabled",
        OperationalDecision::SelfHealingSreDisabled => "self_healing_sre_disabled",
        OperationalDecision::PromptInjectionTainted => "prompt_injection_tainted",
    }
}

mod actions;
mod admission;
mod evidence;
mod hosts;
mod probe;
mod status;
#[cfg(test)]
pub(super) mod test_support;
mod transaction_review;
mod validation;
mod worker;
mod workers;

pub use evidence::{EvidenceRegistry, QuarantineConfig, QuarantineMetadata};
pub use hosts::{
    ChainHost, ConsensusHost, ExecutionObservationHost, MempoolHost, NetworkDefenseHost,
    NoopConsensusHost, NoopNetworkDefenseHost, NoopResourceHealthHost, NoopRpcShieldHost,
    ProbeHost, ResourceHealthHost, RpcShieldHost, RuntimeConfig, RuntimeHost,
};
pub use status::{AiAgentStatusSnapshot, DiagnoseNowReport, EvidenceQueueStats, SyncAssessment};
pub(crate) use worker::SharedModelProvider;
pub use worker::{
    NodeModelProvider, RuntimeInner, WorkerEvent, WorkerInput, WorkerState, build_model_provider,
};
