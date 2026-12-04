use crate::OperationalAction;
use crate::chain_journal::ChainJournal;
use crate::evidence::EvidenceAuthority;
use crate::probe::{OperationId, ProbeAuthorizerMetadata};
use crate::store_files::{StoreFileError, hash_json_value, unix_time_ms, valid_hash};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use thiserror::Error;

pub const ACTION_LOG_SCHEMA_VERSION: u16 = 1;

pub use crate::chain_journal::RotatingJournalOptions as DurableActionLogOptions;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionResourceReservation {
    pub slots: u16,
    pub memory_bytes: u64,
    pub max_runtime_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionCatalogEntry {
    pub action: OperationalAction,
    pub maximum_reservation: ActionResourceReservation,
    pub target_required: bool,
}

pub const OPERATIONAL_ACTION_CATALOG: [ActionCatalogEntry; 6] = [
    ActionCatalogEntry {
        action: OperationalAction::IncreaseSampling,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 65_536,
            max_runtime_ms: 1_000,
        },
        target_required: false,
    },
    ActionCatalogEntry {
        action: OperationalAction::StartProbeRequest,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 524_288,
            max_runtime_ms: 30_000,
        },
        target_required: false,
    },
    ActionCatalogEntry {
        action: OperationalAction::QuarantineTransaction,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 65_536,
            max_runtime_ms: 1_000,
        },
        target_required: true,
    },
    ActionCatalogEntry {
        action: OperationalAction::ReleaseTransaction,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 65_536,
            max_runtime_ms: 1_000,
        },
        target_required: true,
    },
    ActionCatalogEntry {
        action: OperationalAction::RestartAiWorker,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 131_072,
            max_runtime_ms: 5_000,
        },
        target_required: false,
    },
    ActionCatalogEntry {
        action: OperationalAction::RestartConsensus,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 131_072,
            max_runtime_ms: 10_000,
        },
        target_required: false,
    },
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurableActionBinding {
    pub schema_version: u16,
    pub operation_id: OperationId,
    pub action: OperationalAction,
    pub target: Option<String>,
    pub authorizer: ProbeAuthorizerMetadata,
    pub reservation: ActionResourceReservation,
}

impl DurableActionBinding {
    pub fn new(
        operation_id: OperationId,
        action: OperationalAction,
        target: Option<String>,
        authorizer: ProbeAuthorizerMetadata,
        reservation: ActionResourceReservation,
    ) -> Result<Self, DurableActionError> {
        let binding = Self {
            schema_version: ACTION_LOG_SCHEMA_VERSION,
            operation_id,
            action,
            target,
            authorizer,
            reservation,
        };
        binding.validate()?;
        Ok(binding)
    }

    pub fn validate(&self) -> Result<(), DurableActionError> {
        if self.schema_version != ACTION_LOG_SCHEMA_VERSION {
            return Err(DurableActionError::UnsupportedVersion(self.schema_version));
        }
        if self.authorizer.authority != EvidenceAuthority::DeterministicRule {
            return Err(DurableActionError::UntrustedAuthorizer);
        }
        if self.authorizer.evidence_id.is_empty()
            || !valid_hash(&self.authorizer.evidence_hash)
            || self.authorizer.rule_version.trim().is_empty()
            || self.authorizer.authorized_at_unix_ms == 0
        {
            return Err(DurableActionError::InvalidBinding);
        }
        let catalog = OPERATIONAL_ACTION_CATALOG
            .iter()
            .find(|entry| entry.action == self.action)
            .expect("complete operational action catalog");
        if catalog.target_required && self.target.as_deref().is_none_or(str::is_empty)
            || self
                .target
                .as_ref()
                .is_some_and(|target| target.is_empty() || target.len() > 128)
            || self.reservation.slots == 0
            || self.reservation.memory_bytes == 0
            || self.reservation.max_runtime_ms == 0
            || self.reservation.slots > catalog.maximum_reservation.slots
            || self.reservation.memory_bytes > catalog.maximum_reservation.memory_bytes
            || self.reservation.max_runtime_ms > catalog.maximum_reservation.max_runtime_ms
        {
            return Err(DurableActionError::InvalidReservation);
        }
        Ok(())
    }

    pub fn binding_hash(&self) -> Result<String, DurableActionError> {
        hash_json_value(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurableActionState {
    AuthorizedReserved,
    ReadyForEffect,
    EffectInFlight,
    EffectApplied,
    FailedBeforeEffect,
    Uncertain,
    ReconciliationRequired,
    Completed,
}

impl DurableActionState {
    #[must_use]
    pub const fn effect_may_have_occurred(self) -> bool {
        matches!(
            self,
            Self::EffectInFlight
                | Self::EffectApplied
                | Self::Uncertain
                | Self::ReconciliationRequired
                | Self::Completed
        )
    }

    #[must_use]
    pub const fn may_execute(self) -> bool {
        matches!(self, Self::ReadyForEffect)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurableActionSnapshot {
    pub binding: DurableActionBinding,
    pub binding_hash: String,
    pub state: DurableActionState,
    pub updated_at_unix_ms: u64,
    pub outcome_code: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionTransition {
    PreAuditSucceeded,
    PreAuditFailed,
    EffectStarted,
    EffectCompleted,
    EffectCompletionLost,
    PostAuditSucceeded,
    PostAuditFailed,
}

impl ActionTransition {
    /// The state the transition moves an operation to.
    pub const fn target(self) -> DurableActionState {
        match self {
            Self::PreAuditSucceeded => DurableActionState::ReadyForEffect,
            Self::PreAuditFailed => DurableActionState::FailedBeforeEffect,
            Self::EffectStarted => DurableActionState::EffectInFlight,
            Self::EffectCompleted => DurableActionState::EffectApplied,
            Self::EffectCompletionLost => DurableActionState::Uncertain,
            Self::PostAuditSucceeded => DurableActionState::Completed,
            Self::PostAuditFailed => DurableActionState::ReconciliationRequired,
        }
    }
}

/// Outcome code journaled when a restart finds an applied effect whose post
/// audit never completed.
const INTERRUPTED_POST_AUDIT_OUTCOME: &str = "post_effect_audit_incomplete";

/// Outcome code recorded for each legal state change, `None` when the change
/// itself is impossible. Live transitions, reconciliation and journal replay all
/// read this one table.
fn transition_outcome(from: DurableActionState, to: DurableActionState) -> Option<&'static str> {
    Some(match (from, to) {
        (DurableActionState::AuthorizedReserved, DurableActionState::ReadyForEffect) => {
            "pre_audit_succeeded"
        }
        (DurableActionState::AuthorizedReserved, DurableActionState::FailedBeforeEffect) => {
            "pre_audit_failed"
        }
        (DurableActionState::ReadyForEffect, DurableActionState::EffectInFlight) => {
            "effect_started"
        }
        (DurableActionState::EffectInFlight, DurableActionState::EffectApplied) => {
            "effect_completed"
        }
        (DurableActionState::EffectInFlight, DurableActionState::Uncertain) => "completion_lost",
        (DurableActionState::EffectApplied, DurableActionState::Completed) => {
            "post_audit_succeeded"
        }
        (DurableActionState::EffectApplied, DurableActionState::ReconciliationRequired) => {
            "post_audit_failed"
        }
        (
            DurableActionState::Uncertain | DurableActionState::ReconciliationRequired,
            DurableActionState::Completed,
        ) => "reconciled_completed",
        (
            DurableActionState::Uncertain | DurableActionState::ReconciliationRequired,
            DurableActionState::FailedBeforeEffect,
        ) => "reconciled_absent",
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconciliationDecision {
    ConfirmedAndAudited,
    ConfirmedAbsent,
}

impl ReconciliationDecision {
    /// The state a reconciled operation ends in.
    const fn target(self) -> DurableActionState {
        match self {
            Self::ConfirmedAndAudited => DurableActionState::Completed,
            Self::ConfirmedAbsent => DurableActionState::FailedBeforeEffect,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionAdmissionOutcome {
    Admitted(DurableActionSnapshot),
    Existing(DurableActionSnapshot),
}

#[derive(Debug)]
struct DurableActionLogState {
    journal: ChainJournal,
    operations: BTreeMap<OperationId, DurableActionSnapshot>,
}

/// Synchronous durable state machine. Callers place it behind the bounded admission API.
#[derive(Debug)]
pub struct DurableActionLog {
    state: Mutex<DurableActionLogState>,
}

impl DurableActionLog {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DurableActionError> {
        Self::open_with_options(path, DurableActionLogOptions::default())
    }

    /// Opens (or creates) the log with an explicit rotation policy.
    ///
    /// Fails closed (see [`DurableActionLogOptions`]) when any retained generation or
    /// the cross-file checkpoint chain is broken. If a previous rotation was
    /// interrupted between the rename and the checkpoint write (the active file is
    /// missing or empty while generations remain), the active file is re-created with
    /// the checkpoint linking to the retained tail.
    pub fn open_with_options(
        path: impl AsRef<Path>,
        options: DurableActionLogOptions,
    ) -> Result<Self, DurableActionError> {
        let mut operations = BTreeMap::new();
        let journal = ChainJournal::open::<ActionJournalEntry, _>(
            path.as_ref(),
            options.rotation_policy(),
            |entry, history_pruned| replay_entry(entry, history_pruned, &mut operations),
        )?;
        let log = Self {
            state: Mutex::new(DurableActionLogState {
                journal,
                operations,
            }),
        };
        log.mark_interrupted_operations()?;
        Ok(log)
    }

    pub fn admit(
        &self,
        binding: DurableActionBinding,
        now_unix_ms: u64,
    ) -> Result<ActionAdmissionOutcome, DurableActionError> {
        binding.validate()?;
        if now_unix_ms == 0 || binding.authorizer.authorized_at_unix_ms > now_unix_ms {
            return Err(DurableActionError::InvalidTimestamp);
        }
        let binding_hash = binding.binding_hash()?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| DurableActionError::Unavailable)?;
        if let Some(existing) = state.operations.get(&binding.operation_id) {
            return if existing.binding_hash == binding_hash {
                Ok(ActionAdmissionOutcome::Existing(existing.clone()))
            } else {
                Err(DurableActionError::BindingConflict)
            };
        }
        let snapshot = DurableActionSnapshot {
            binding,
            binding_hash,
            state: DurableActionState::AuthorizedReserved,
            updated_at_unix_ms: now_unix_ms,
            outcome_code: "authorized_reserved".to_owned(),
        };
        append_snapshot(&mut state, snapshot.clone())?;
        Ok(ActionAdmissionOutcome::Admitted(snapshot))
    }

    pub fn transition(
        &self,
        operation_id: &OperationId,
        transition: ActionTransition,
        now_unix_ms: u64,
    ) -> Result<DurableActionSnapshot, DurableActionError> {
        self.advance(operation_id, now_unix_ms, |state| {
            transition_outcome(state, transition.target())
                .map(|outcome_code| (transition.target(), outcome_code))
                .ok_or(DurableActionError::InvalidTransition { from: state })
        })
    }

    pub fn query(
        &self,
        operation_id: &OperationId,
    ) -> Result<Option<DurableActionSnapshot>, DurableActionError> {
        self.state
            .lock()
            .map(|state| state.operations.get(operation_id).cloned())
            .map_err(|_| DurableActionError::Unavailable)
    }

    pub fn reconcile(
        &self,
        operation_id: &OperationId,
        decision: ReconciliationDecision,
        now_unix_ms: u64,
    ) -> Result<DurableActionSnapshot, DurableActionError> {
        self.advance(operation_id, now_unix_ms, |state| {
            transition_outcome(state, decision.target())
                .map(|outcome_code| (decision.target(), outcome_code))
                .ok_or(DurableActionError::InvalidTransition { from: state })
        })
    }

    /// Journals the operation's move to the state and outcome code `decide`
    /// selects from its current state, atomically under the journal lock.
    fn advance(
        &self,
        operation_id: &OperationId,
        now_unix_ms: u64,
        decide: impl FnOnce(
            DurableActionState,
        ) -> Result<(DurableActionState, &'static str), DurableActionError>,
    ) -> Result<DurableActionSnapshot, DurableActionError> {
        if now_unix_ms == 0 {
            return Err(DurableActionError::InvalidTimestamp);
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| DurableActionError::Unavailable)?;
        let mut snapshot = state
            .operations
            .get(operation_id)
            .cloned()
            .ok_or(DurableActionError::NotFound)?;
        let (next, outcome_code) = decide(snapshot.state)?;
        snapshot.state = next;
        snapshot.updated_at_unix_ms = now_unix_ms;
        outcome_code.clone_into(&mut snapshot.outcome_code);
        append_snapshot(&mut state, snapshot.clone())?;
        Ok(snapshot)
    }

    /// Moves every operation a crash left mid-effect to the state that requires
    /// reconciliation before anything else may happen to it.
    fn mark_interrupted_operations(&self) -> Result<(), DurableActionError> {
        let interrupted = {
            let state = self
                .state
                .lock()
                .map_err(|_| DurableActionError::Unavailable)?;
            state
                .operations
                .iter()
                .filter_map(|(id, snapshot)| match snapshot.state {
                    DurableActionState::EffectInFlight => {
                        Some((id.clone(), DurableActionState::Uncertain, "completion_lost"))
                    }
                    DurableActionState::EffectApplied => Some((
                        id.clone(),
                        DurableActionState::ReconciliationRequired,
                        INTERRUPTED_POST_AUDIT_OUTCOME,
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for (operation_id, next, outcome_code) in interrupted {
            self.advance(&operation_id, unix_time_ms(), |_| Ok((next, outcome_code)))?;
        }
        Ok(())
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DurableActionError {
    #[error("unsupported durable action schema version: {0}")]
    UnsupportedVersion(u16),
    #[error("durable action binding is invalid")]
    InvalidBinding,
    #[error("durable action log rotation options are invalid")]
    InvalidOptions,
    #[error("durable action resource reservation is invalid")]
    InvalidReservation,
    #[error("model or observation authority cannot authorize a durable action")]
    UntrustedAuthorizer,
    #[error("operation ID is already bound to different content")]
    BindingConflict,
    #[error("durable action operation was not found")]
    NotFound,
    #[error("invalid durable action transition from {from:?}")]
    InvalidTransition { from: DurableActionState },
    #[error("durable action timestamp is invalid")]
    InvalidTimestamp,
    #[error("durable action log is unavailable")]
    Unavailable,
    #[error("durable action serialization failed")]
    Serialization,
    #[error("durable action journal is broken at sequence {0}")]
    BrokenJournal(u64),
}

impl StoreFileError for DurableActionError {
    fn unavailable() -> Self {
        Self::Unavailable
    }

    fn serialization() -> Self {
        Self::Serialization
    }

    fn invalid_options() -> Self {
        Self::InvalidOptions
    }

    fn unsupported_version(version: u16) -> Self {
        Self::UnsupportedVersion(version)
    }

    fn broken(sequence: u64) -> Self {
        Self::BrokenJournal(sequence)
    }
}

mod journal;

use journal::{ActionJournalEntry, append_snapshot, replay_entry};

#[cfg(test)]
mod tests;
