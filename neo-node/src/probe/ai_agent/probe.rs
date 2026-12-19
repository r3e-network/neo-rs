use crate::probe::ai_agent::evidence::{
    EvidenceAuthority, EvidenceItem, EvidenceKind, EvidenceRecord, EvidenceSource,
};
use crate::probe::ai_agent::store_files::{hex_sha256, valid_hash};
use async_trait::async_trait;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use thiserror::Error;
use tokio::sync::mpsc;

/// Current schema version for restricted probe job and outcome payloads.
pub const PROBE_SCHEMA_VERSION: u16 = 1;
/// Hard ceiling in milliseconds for any single restricted probe replay.
pub const MAX_PROBE_DURATION_MS: u64 = 30_000;
/// Hard ceiling in bytes for serialized probe observations.
pub const MAX_PROBE_OUTPUT_BYTES: u64 = 262_144;
/// Hard ceiling on distinct observation entries emitted by one probe run.
pub const MAX_PROBE_OBSERVATIONS: u16 = 256;
/// Maximum serialized byte length of an unsigned probe transaction payload.
pub const MAX_PROBE_TRANSACTION_BYTES: usize = 262_144;
/// Deterministic rule version identifier for parent-evaluated probe findings.
pub const PROBE_DETERMINISTIC_RULE_VERSION: &str = "restricted-probe-result-v1";
pub(crate) const MAX_PROBE_RESULT_FRESHNESS_MS: u64 = 30_000;

macro_rules! typed_id {
    ($name:ident, $label:literal) => {
        #[doc = concat!("Validated ", $label, " string wrapper.")]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Validates and constructs a new identifier (1-48 ASCII alphanumeric, `-`, `_`, `.` chars).
            pub fn new(value: impl Into<String>) -> Result<Self, ProbeContractError> {
                let value = value.into();
                if value.is_empty()
                    || value.len() > 48
                    || !value.chars().all(|character| {
                        character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
                    })
                {
                    return Err(ProbeContractError::InvalidId($label));
                }
                Ok(Self(value))
            }

            /// Returns the validated identifier string slice.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Self::new(value).map_err(serde::de::Error::custom)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

typed_id!(OperationId, "operation_id");
typed_id!(RunId, "run_id");

/// Compatibility name retained for existing callers.
pub type ProbeRunId = RunId;

/// Validated, context-bound job specification submitted to the restricted probe worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeJob {
    /// Probe contract schema version.
    pub schema_version: u16,
    /// Unique operation identifier tying this job to durable action tracking.
    pub operation_id: OperationId,
    /// Unique identifier for this individual probe run.
    pub run_id: RunId,
    /// Bounded probe action to execute.
    pub action: ProbeAction,
    /// Unsigned transaction payload bound to the probe job.
    pub transaction: ProbeTransaction,
    /// Chain tip height, hash, and node identity context for the replay.
    pub context: ProbeContext,
    /// Worker binary hash and version expected by the parent node.
    pub build: ProbeBuild,
    /// Resource and duration limits enforced on the probe execution.
    pub budget: ProbeBudget,
    /// Deterministic rule evidence metadata authorizing this probe job.
    pub authorizer: AuthorizerMetadata,
}

impl ProbeJob {
    /// Constructs and validates a new [`ProbeJob`] at [`PROBE_SCHEMA_VERSION`].
    pub fn new(
        operation_id: OperationId,
        run_id: RunId,
        action: ProbeAction,
        transaction: ProbeTransaction,
        context: ProbeContext,
        build: ProbeBuild,
        budget: ProbeBudget,
        authorizer: AuthorizerMetadata,
    ) -> Result<Self, ProbeContractError> {
        let job = Self {
            schema_version: PROBE_SCHEMA_VERSION,
            operation_id,
            run_id,
            action,
            transaction,
            context,
            build,
            budget,
            authorizer,
        };
        job.validate()?;
        Ok(job)
    }

    /// Validates schema version, nested bindings, budget caps, and authorization timestamps.
    pub fn validate(&self) -> Result<(), ProbeContractError> {
        if self.schema_version != PROBE_SCHEMA_VERSION {
            return Err(ProbeContractError::UnsupportedVersion(self.schema_version));
        }
        self.transaction.validate()?;
        self.context.validate()?;
        self.build.validate()?;
        self.budget.validate_for(self.action)?;
        self.authorizer.validate()?;
        if self.authorizer.authorized_at_unix_ms > self.context.requested_at_unix_ms {
            return Err(ProbeContractError::InvalidAuthorizer);
        }
        Ok(())
    }

    /// Validates the job and computes its canonical SHA-256 binding hash.
    pub fn binding_hash(&self) -> Result<String, ProbeContractError> {
        self.validate()?;
        hash_serializable(self)
    }
}

fn hash_serializable(value: &impl Serialize) -> Result<String, ProbeContractError> {
    let encoded = serde_json::to_vec(value).map_err(|_| ProbeContractError::Serialization)?;
    let hash = hex_sha256(&encoded);
    if !valid_hash(&hash) {
        return Err(ProbeContractError::ZeroContentHash);
    }
    Ok(hash)
}

/// Bounded non-blocking admission sender for validated [`ProbeJob`] requests.
#[derive(Debug, Clone)]
pub struct ProbeAdmissionSender {
    sender: mpsc::Sender<ProbeJob>,
}

/// Receiver end of the bounded probe job admission queue.
#[derive(Debug)]
pub struct ProbeAdmissionReceiver {
    receiver: mpsc::Receiver<ProbeJob>,
}

/// Outcome of a non-blocking [`ProbeAdmissionSender`] submission attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeAdmissionResult {
    /// Job passed validation and was placed onto the bounded queue.
    Enqueued,
    /// Queue was at capacity and the job was rejected.
    RejectedFull,
    /// Queue receiver was closed and the job was rejected.
    RejectedClosed,
    /// Job failed contract validation and was rejected before queueing.
    RejectedInvalid,
}

impl ProbeAdmissionSender {
    /// Creates a bounded probe admission channel with non-zero `capacity`.
    pub fn bounded(capacity: usize) -> Result<(Self, ProbeAdmissionReceiver), ProbeContractError> {
        if capacity == 0 {
            return Err(ProbeContractError::ZeroCapacity);
        }
        let (sender, receiver) = mpsc::channel(capacity);
        Ok((Self { sender }, ProbeAdmissionReceiver { receiver }))
    }

    /// Validates `job` and attempts to enqueue it without blocking.
    #[must_use]
    pub fn try_submit(&self, job: ProbeJob) -> ProbeAdmissionResult {
        if job.validate().is_err() {
            return ProbeAdmissionResult::RejectedInvalid;
        }
        match self.sender.try_send(job) {
            Ok(()) => ProbeAdmissionResult::Enqueued,
            Err(mpsc::error::TrySendError::Full(_)) => ProbeAdmissionResult::RejectedFull,
            Err(mpsc::error::TrySendError::Closed(_)) => ProbeAdmissionResult::RejectedClosed,
        }
    }

    /// Alias for [`Self::try_submit`].
    #[must_use]
    pub fn try_admit(&self, job: ProbeJob) -> ProbeAdmissionResult {
        self.try_submit(job)
    }
}

impl ProbeAdmissionReceiver {
    /// Awaits the next admitted [`ProbeJob`], returning `None` when the sender closes.
    pub async fn recv(&mut self) -> Option<ProbeJob> {
        self.receiver.recv().await
    }
}

/// Restricted read-only probe interface exposed to operational tooling.
#[async_trait]
pub trait RestrictedProbe: Send + Sync {
    /// Executes a restricted probe request and returns key-value observations.
    async fn request(&self, request: ProbeRequest) -> Result<Vec<(String, String)>, ProbeError>;
}

/// Fail-closed [`RestrictedProbe`] stub that always reports [`ProbeError::Unavailable`].
#[derive(Debug, Default, Clone, Copy)]
pub struct FailClosedProbe;

#[async_trait]
impl RestrictedProbe for FailClosedProbe {
    async fn request(&self, _request: ProbeRequest) -> Result<Vec<(String, String)>, ProbeError> {
        Err(ProbeError::Unavailable)
    }
}

/// Errors returned by [`RestrictedProbe`] requests.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProbeError {
    /// Probe worker is disabled or not attached.
    #[error("restricted probe worker is unavailable")]
    Unavailable,
    /// Probe request was rejected by worker containment or policy.
    #[error("restricted probe request was rejected")]
    Rejected,
}

/// Errors returned when validating probe contracts, jobs, and double-replay outcomes.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProbeContractError {
    /// Identifier string was empty, oversized, or contained disallowed characters.
    #[error("invalid {0}")]
    InvalidId(&'static str),
    /// Probe job or outcome schema version is unsupported.
    #[error("unsupported probe schema version: {0}")]
    UnsupportedVersion(u16),
    /// Probe transaction bytes or hash binding failed validation.
    #[error("probe transaction binding is invalid")]
    InvalidTransaction,
    /// Probe context height, tip hash, timestamp, or node ID failed validation.
    #[error("probe context is invalid")]
    InvalidContext,
    /// Probe build binary hash or version failed validation.
    #[error("probe build binding is invalid")]
    InvalidBuild,
    /// Requested probe budget exceeded the per-action catalog ceiling.
    #[error("probe budget exceeds the per-action catalog")]
    BudgetExceeded,
    /// Authorizer metadata fields or timestamp failed validation.
    #[error("probe authorizer is invalid")]
    InvalidAuthorizer,
    /// Probe authorizer did not carry [`EvidenceAuthority::DeterministicRule`].
    #[error("probe authorizer is not a deterministic rule")]
    UntrustedAuthorizer,
    /// Outcome did not match the trusted local node and build identity.
    #[error("probe result did not come from the trusted local diagnostics identity")]
    UntrustedDiagnosticsIdentity,
    /// Worker outcome attempted to claim authority above `Observation`.
    #[error("probe outcome claimed model or deterministic authority")]
    UntrustedOutcomeAuthority,
    /// Worker outcome identifiers or job hash did not match the submitted job.
    #[error("probe outcome is not bound to its admitted job")]
    BindingMismatch,
    /// Two consecutive probe replays produced differing outcomes.
    #[error("the two fresh probe replays did not match exactly")]
    ReplayMismatch,
    /// Probe replay failed or exceeded the freshness window.
    #[error("the probe replay outcome is stale or unsuccessful")]
    StaleOutcome,
    /// Probe replay exceeded its allotted duration, output bytes, or observation count.
    #[error("probe outcome exceeds its budget")]
    OutcomeOutsideBudget,
    /// Probe outcome payload structure failed validation.
    #[error("probe outcome is invalid")]
    InvalidOutcome,
    /// Parent-validated probe result failed deterministic rule prerequisites.
    #[error("validated probe result is invalid")]
    InvalidValidatedResult,
    /// JSON serialization failed while hashing or validating probe payloads.
    #[error("probe contract serialization failed")]
    Serialization,
    /// Computed content hash failed zero/format validation.
    #[error("probe binding produced an invalid zero content hash")]
    ZeroContentHash,
    /// Probe admission queue capacity was zero.
    #[error("probe admission capacity must be non-zero")]
    ZeroCapacity,
    /// Underlying evidence record construction or verification failed.
    #[error(transparent)]
    Evidence(#[from] crate::probe::ai_agent::evidence::EvidenceError),
}

mod outcome;
mod spec;

pub use outcome::{
    AuthorizerMetadata, ProbeAuthorizerMetadata, ProbeDeterministicRule, ProbeOutcome,
    ProbeOutcomeStatus, ProbeResult, ProbeResultValidator, ProbeRuleFinding, ProbeRuleFindingKind,
    TrustedLocalDiagnosticsIdentity, ValidatedProbeResult,
};
pub use spec::{
    PROBE_ACTION_CATALOG, ProbeAction, ProbeActionSpec, ProbeBudget, ProbeBuild, ProbeContext,
    ProbeRequest, ProbeTransaction,
};

#[cfg(test)]
mod tests;
