//! Capability-limited AI-assisted diagnostics for Neo N3 operations.
//!
//! Detection and policy validation are deterministic. Models receive only a
//! versioned, redacted evidence bundle and can return recommendations from a
//! fixed action catalog. This crate exposes no signing, wallet, shell, file, or
//! model-selected network tooling.

mod action_store;
mod admission;
mod agent;
mod audit;
mod chain_journal;
mod config;
/// Immutable compile-time AI safety constitution and operational ceilings.
pub mod constitution;
/// Autonomous OODA loop and governed external defense proposals.
pub mod decision;
/// Reversible TTL-bounded defense lease manager enforcing [`AiConstitution`].
pub mod defense;
mod diagnosis;
mod durable_actions;
mod evidence;
/// Hash-chained episodic memory ledger and constitutionally bounded policy self-tuner.
pub mod learning;
mod operations;
/// Five-plane autonomous perception snapshots, SLI scoring, and anomaly detectors.
pub mod perception;
mod probe;
mod provider;
mod runtime;
/// `agentskills.io`-compliant Hermes `SKILL.md` and `MEMORY.md` distiller.
pub mod skills;
mod stall;
mod store_files;
/// Prompt-injection taint isolation helpers.
///
/// The canonical live `PolicyVault` resides in `neo_keystore::signing::PolicyVault`,
/// and the live pre-simulation transfer firewall resides in
/// `neo_rpc_server::smart_contract::invocation`.
pub mod taint;
/// Closed-loop post-action outcome verifier and multi-step SRE escalation ladder.
pub mod verification;

pub use action_store::{
    ActionBinding, ActionRecord, ActionState, ActionStoreError, ActionStoreOptions, AdmitOutcome,
    DurableActionStore,
};
pub use admission::{
    SENDER_ADMISSION_BURST_TRIGGER, SenderBurst, SenderBurstDetector, is_sender_authorized_failure,
};
pub use agent::{AgentError, DiagnosticAgent, DiagnosticReport, ModelFailure};
pub use audit::{
    AUDIT_MEMORY_WINDOW_DEFAULT, AUDIT_ROTATE_DEFAULT_GENERATIONS, AUDIT_ROTATE_DEFAULT_MAX_BYTES,
    AUDIT_ROTATE_DEFAULT_MAX_EVENTS, AuditError, AuditEvent, AuditEventKind, AuditInput, AuditLog,
    FileAuditLog, FileAuditLogOptions, MemoryAuditLog, verify_audit_chain, verify_audit_log_files,
    verify_audit_tail_chain,
};
pub use config::{DiagnosticsSection, ModelProviderSection};
pub use constitution::{AiConstitution, CONSTITUTION_VERSION};
pub use decision::{
    DefenseProposal, DefenseProposalReceipt, DefenseProposalRejection, MAX_RECENT_DIAGNOSES,
    PerceptionTickReport,
};
pub use defense::{
    DecisionOrigin, DefenseLease, DefenseLeaseManager, DefenseRejection, LeaseRollback,
    RollbackReason, inverse_action,
};
pub use diagnosis::{
    ACTION_CATALOG, ActionId, ActionPolicy, ActionRecommendation, Diagnosis, DiagnosisError,
    DiagnosisValidator,
};
pub use durable_actions::{
    ACTION_LOG_SCHEMA_VERSION, ActionAdmissionOutcome, ActionCatalogEntry,
    ActionResourceReservation, ActionTransition, DurableActionBinding, DurableActionError,
    DurableActionLog, DurableActionLogOptions, DurableActionSnapshot, DurableActionState,
    OPERATIONAL_ACTION_CATALOG, ReconciliationDecision,
};
pub use evidence::{
    EVIDENCE_SCHEMA_VERSION, EvidenceAuthority, EvidenceBundle, EvidenceError, EvidenceItem,
    EvidenceKind, EvidenceRecord, EvidenceSource,
};
pub use learning::{
    AdaptivePolicyTuner, EpisodeInput, EpisodeVerdict, EpisodicError, EpisodicMemoryLedger,
    EpisodicRecord, EpisodicStats, MAX_MEMORY_EPISODES, PlaybookArmStats,
};
pub use operations::{
    ActionEvidence, EvidenceExportError, EvidenceExportStats, EvidenceExporter, EvidenceReceiver,
    ExportResult, OperationalAction, OperationalActionRequest, OperationalDecision,
    OperationalPolicy, OperationalPolicyConfig, OperationalSafetyState,
};
pub use perception::{
    AdaptiveThresholds, AnomalyDetectorSuite, AnomalyKind, ChainConsensusPlane, DetectedAnomaly,
    MempoolExecutionPlane, NodePerceptionSnapshot, NodeSliScore, P2pThreatPlane,
    PERCEPTION_RULE_VERSION, PeerThreatSample, ResourceHealthPlane, RpcOffenderSample,
    RpcPressurePlane, compute_sli,
};
pub use probe::{
    AuthorizerMetadata, FailClosedProbe, MAX_PROBE_DURATION_MS, MAX_PROBE_OBSERVATIONS,
    MAX_PROBE_OUTPUT_BYTES, MAX_PROBE_TRANSACTION_BYTES, OperationId, PROBE_ACTION_CATALOG,
    PROBE_DETERMINISTIC_RULE_VERSION, PROBE_SCHEMA_VERSION, ProbeAction, ProbeActionSpec,
    ProbeAdmissionReceiver, ProbeAdmissionResult, ProbeAdmissionSender, ProbeAuthorizerMetadata,
    ProbeBudget, ProbeBuild, ProbeContext, ProbeContractError, ProbeDeterministicRule, ProbeError,
    ProbeJob, ProbeOutcome, ProbeOutcomeStatus, ProbeRequest, ProbeResult, ProbeResultValidator,
    ProbeRuleFinding, ProbeRuleFindingKind, ProbeRunId, ProbeTransaction, RestrictedProbe, RunId,
    TrustedLocalDiagnosticsIdentity, ValidatedProbeResult,
};
pub use provider::{
    AnthropicProvider, CircuitBreakerConfig, CredentialEnv, GovernedProvider, HermesProvider,
    HttpProviderConfig, ModelProvider, ModelRequest, ModelResponse, OllamaProvider,
    OpenAiCompatibleProvider, ProviderError, ProviderKind, RuntimeLimits,
    extract_hermes_json_payload,
};
pub use runtime::{
    ActionResult, AdmissionVerdict, AiAgentRuntime, AiAgentStatusSnapshot, ChainBlockHash,
    ChainHost, ConsensusHost, DiagnoseNowReport, EvidenceQueueStats, EvidenceSubmitResult,
    ExecutionObservation, ExecutionObservationHost, MempoolHost, NetworkDefenseHost,
    NoopConsensusHost, NoopNetworkDefenseHost, NoopResourceHealthHost, NoopRpcShieldHost,
    PeerObservation, ProbeCompletion, ProbeControl, ProbeHost, ProbeSession, ProbeSessionConfig,
    ProbeSubmissionError, QuarantineConfig, QuarantineExpiryReview, QuarantineMetadata,
    ResourceHealthHost, RpcShieldHost, RuntimeHost, SenderQuarantine, SyncAssessment,
    TRANSACTION_EXECUTION_OBSERVATION_RULE_VERSION,
    TRANSACTION_EXECUTION_OBSERVATION_SCHEMA_VERSION, UnsignedTransaction,
};
#[doc(hidden)]
pub use runtime::{
    EvidenceRegistry, NodeModelProvider, RuntimeConfig, RuntimeInner, WorkerEvent, WorkerInput,
    WorkerState, action_request, advance_last_progress, build_model_provider, receive_worker_event,
};
pub use skills::{HermesSkillDistiller, MIN_TRIALS_FOR_SKILL, SkillSummary, validate_slug};
pub use stall::{
    ConsensusObservation, DetectionResult, StallDetector, StallLevel, StallPolicy,
    StallPolicyError, UnknownReason,
};
#[doc(hidden)]
pub use store_files::{unix_time_ms, valid_hash};
pub use taint::{
    UNTRUSTED_ONCHAIN_TAINT_TAG, UntrustedOnChainEnvelope, contains_prompt_injection_pattern,
    redact_secrets_in_text, sanitize_onchain_text, wrap_untrusted_onchain_data,
};
pub use verification::{
    DEFAULT_VERIFICATION_DELAY_MS, MAX_ESCALATION_STEP, OutcomeVerifier, PendingVerification,
    VerificationOutcome, next_escalation_action,
};
