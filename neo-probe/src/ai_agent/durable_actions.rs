use crate::ai_agent::OperationalAction;
use crate::ai_agent::chain_journal::ChainJournal;
use crate::ai_agent::evidence::EvidenceAuthority;
use crate::ai_agent::probe::{OperationId, ProbeAuthorizerMetadata};
use crate::ai_agent::store_files::{StoreFileError, hash_json_value, unix_time_ms, valid_hash};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use thiserror::Error;

/// Current schema version for durable operational action records.
pub const ACTION_LOG_SCHEMA_VERSION: u16 = 1;

pub use crate::ai_agent::chain_journal::RotatingJournalOptions as DurableActionLogOptions;

/// Bounded execution resource budget reserved for a durable operational action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionResourceReservation {
    /// Worker concurrency slots reserved for the action.
    pub slots: u16,
    /// Memory ceiling in bytes reserved for the action.
    pub memory_bytes: u64,
    /// Maximum runtime in milliseconds permitted for the action.
    pub max_runtime_ms: u64,
}

/// Catalog entry defining the resource limits and target requirement for an [`OperationalAction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionCatalogEntry {
    /// Operational action governed by this catalog entry.
    pub action: OperationalAction,
    /// Upper bound on resources an action of this kind may reserve.
    pub maximum_reservation: ActionResourceReservation,
    /// Whether the action requires a non-empty target identifier.
    pub target_required: bool,
}

/// Fixed catalog of supported operational actions and their resource caps.
pub const OPERATIONAL_ACTION_CATALOG: [ActionCatalogEntry; 24] = [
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
    ActionCatalogEntry {
        action: OperationalAction::QuarantinePeerIp,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 65_536,
            max_runtime_ms: 2_000,
        },
        target_required: true,
    },
    ActionCatalogEntry {
        action: OperationalAction::ReleasePeerIp,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 65_536,
            max_runtime_ms: 2_000,
        },
        target_required: true,
    },
    ActionCatalogEntry {
        action: OperationalAction::TightenRpcShield,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 32_768,
            max_runtime_ms: 1_000,
        },
        target_required: false,
    },
    ActionCatalogEntry {
        action: OperationalAction::RelaxRpcShield,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 32_768,
            max_runtime_ms: 1_000,
        },
        target_required: false,
    },
    ActionCatalogEntry {
        action: OperationalAction::RaiseMempoolFeeFloor,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 32_768,
            max_runtime_ms: 1_000,
        },
        target_required: false,
    },
    ActionCatalogEntry {
        action: OperationalAction::ResetMempoolFeeFloor,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 32_768,
            max_runtime_ms: 1_000,
        },
        target_required: false,
    },
    ActionCatalogEntry {
        action: OperationalAction::BlacklistTransaction,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 65_536,
            max_runtime_ms: 2_000,
        },
        target_required: true,
    },
    ActionCatalogEntry {
        action: OperationalAction::UnblacklistTransaction,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 32_768,
            max_runtime_ms: 1_000,
        },
        target_required: true,
    },
    ActionCatalogEntry {
        action: OperationalAction::BreakSyncStall,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 65_536,
            max_runtime_ms: 5_000,
        },
        target_required: false,
    },
    ActionCatalogEntry {
        action: OperationalAction::RefreshPeerSwarm,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 65_536,
            max_runtime_ms: 5_000,
        },
        target_required: false,
    },
    ActionCatalogEntry {
        action: OperationalAction::RelieveMemoryPressure,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 65_536,
            max_runtime_ms: 5_000,
        },
        target_required: false,
    },
    ActionCatalogEntry {
        action: OperationalAction::EmergencyDiskHygiene,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 65_536,
            max_runtime_ms: 5_000,
        },
        target_required: false,
    },
    ActionCatalogEntry {
        action: OperationalAction::ThrottleRpcClientIp,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 32_768,
            max_runtime_ms: 1_000,
        },
        target_required: true,
    },
    ActionCatalogEntry {
        action: OperationalAction::ReleaseRpcClientIp,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 32_768,
            max_runtime_ms: 1_000,
        },
        target_required: true,
    },
    ActionCatalogEntry {
        action: OperationalAction::TightenRpcRateLimits,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 32_768,
            max_runtime_ms: 1_000,
        },
        target_required: false,
    },
    ActionCatalogEntry {
        action: OperationalAction::RelaxRpcRateLimits,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 32_768,
            max_runtime_ms: 1_000,
        },
        target_required: false,
    },
    ActionCatalogEntry {
        action: OperationalAction::EnableMempoolAntiChurn,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 32_768,
            max_runtime_ms: 1_000,
        },
        target_required: false,
    },
    ActionCatalogEntry {
        action: OperationalAction::DisableMempoolAntiChurn,
        maximum_reservation: ActionResourceReservation {
            slots: 1,
            memory_bytes: 32_768,
            max_runtime_ms: 1_000,
        },
        target_required: false,
    },
];

/// Immutable binding of a durable operational action to its deterministic authorizer and budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurableActionBinding {
    /// Durable action record schema version.
    pub schema_version: u16,
    /// Unique operation identifier for idempotency and tracking.
    pub operation_id: OperationId,
    /// Fixed operational action to perform.
    pub action: OperationalAction,
    /// Optional target identifier required by target-scoped actions.
    pub target: Option<String>,
    /// Deterministic rule evidence metadata authorizing this action.
    pub authorizer: ProbeAuthorizerMetadata,
    /// Resource budget reserved for executing this action.
    pub reservation: ActionResourceReservation,
}

impl DurableActionBinding {
    /// Creates and validates a new durable action binding at the current schema version.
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

    /// Validates schema version, deterministic authority, target requirement, and resource caps.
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

    /// Computes the canonical SHA-256 hash of this binding for conflict detection.
    pub fn binding_hash(&self) -> Result<String, DurableActionError> {
        hash_json_value(self)
    }
}

/// Persisted lifecycle state of an operation in [`DurableActionLog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurableActionState {
    /// Action passed admission and reserved resources prior to pre-effect audit.
    AuthorizedReserved,
    /// Pre-effect audit succeeded and the action is cleared to execute.
    ReadyForEffect,
    /// Effect execution has started and has not yet been recorded as complete.
    EffectInFlight,
    /// Effect succeeded and is awaiting post-effect audit.
    EffectApplied,
    /// Action failed or was confirmed absent before any effect took place.
    FailedBeforeEffect,
    /// Crash or timeout occurred mid-effect, leaving effect status unknown.
    Uncertain,
    /// Effect completed or recovered mid-audit and requires operator reconciliation.
    ReconciliationRequired,
    /// Effect and post-effect audit both completed or were reconciled.
    Completed,
}

impl DurableActionState {
    /// Returns `true` if the action's effect may already have occurred on node state.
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

    /// Returns `true` only when the operation is cleared to begin effect execution.
    #[must_use]
    pub const fn may_execute(self) -> bool {
        matches!(self, Self::ReadyForEffect)
    }
}

/// Persisted snapshot of a durable operation and its current lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurableActionSnapshot {
    /// Bound operational action and authorization metadata.
    pub binding: DurableActionBinding,
    /// Canonical SHA-256 hash of `binding`.
    pub binding_hash: String,
    /// Current state in the durable state machine.
    pub state: DurableActionState,
    /// Unix timestamp in milliseconds of the last recorded transition.
    pub updated_at_unix_ms: u64,
    /// Machine-readable outcome code associated with `state`.
    pub outcome_code: String,
}

/// Explicit state-machine transition events recorded in [`DurableActionLog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionTransition {
    /// Pre-effect audit succeeded.
    PreAuditSucceeded,
    /// Pre-effect audit failed before executing the effect.
    PreAuditFailed,
    /// Effect execution is starting.
    EffectStarted,
    /// Effect execution completed successfully.
    EffectCompleted,
    /// Completion status of an in-flight effect was lost.
    EffectCompletionLost,
    /// Post-effect audit succeeded.
    PostAuditSucceeded,
    /// Post-effect audit failed after the effect applied.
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

/// Resolution decision applied to an operation in `Uncertain` or `ReconciliationRequired` state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconciliationDecision {
    /// Effect was verified to have applied and been audited.
    ConfirmedAndAudited,
    /// Effect was verified not to have applied.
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

/// Result of admitting a [`DurableActionBinding`] into [`DurableActionLog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionAdmissionOutcome {
    /// Newly admitted operation snapshot written to the journal.
    Admitted(DurableActionSnapshot),
    /// Existing operation snapshot returned idempotently for an identical binding hash.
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
    /// Opens (or creates) the durable action log with default rotation options.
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

    /// Admits a binding or returns the existing snapshot when the binding hash matches.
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
        let mut state = self.state.lock();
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

    /// Applies a lifecycle [`ActionTransition`] to `operation_id` and persists it.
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

    /// Returns the latest persisted snapshot for `operation_id`, if present.
    pub fn query(
        &self,
        operation_id: &OperationId,
    ) -> Result<Option<DurableActionSnapshot>, DurableActionError> {
        Ok(self.state.lock().operations.get(operation_id).cloned())
    }

    /// Resolves an operation awaiting reconciliation to a terminal state.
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
        let mut state = self.state.lock();
        let mut snapshot = state
            .operations
            .get(operation_id)
            .cloned()
            .ok_or(DurableActionError::NotFound)?;
        let (next, outcome_code) = decide(snapshot.state)?;
        if now_unix_ms < snapshot.updated_at_unix_ms {
            return Err(DurableActionError::InvalidTimestamp);
        }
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
            let state = self.state.lock();
            state
                .operations
                .iter()
                .filter_map(|(id, snapshot)| match snapshot.state {
                    DurableActionState::EffectInFlight => Some((
                        id.clone(),
                        DurableActionState::Uncertain,
                        "completion_lost",
                        snapshot.updated_at_unix_ms,
                    )),
                    DurableActionState::EffectApplied => Some((
                        id.clone(),
                        DurableActionState::ReconciliationRequired,
                        INTERRUPTED_POST_AUDIT_OUTCOME,
                        snapshot.updated_at_unix_ms,
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for (operation_id, next, outcome_code, prev_ts) in interrupted {
            self.advance(&operation_id, unix_time_ms().max(prev_ts), |_| {
                Ok((next, outcome_code))
            })?;
        }
        Ok(())
    }
}

/// Errors returned by [`DurableActionLog`] and [`DurableActionBinding`] operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DurableActionError {
    /// Durable action schema version is unsupported.
    #[error("unsupported durable action schema version: {0}")]
    UnsupportedVersion(u16),
    /// Action binding fields or authorizer metadata failed validation.
    #[error("durable action binding is invalid")]
    InvalidBinding,
    /// Log rotation options are invalid.
    #[error("durable action log rotation options are invalid")]
    InvalidOptions,
    /// Resource reservation or target constraint violated [`OPERATIONAL_ACTION_CATALOG`].
    #[error("durable action resource reservation is invalid")]
    InvalidReservation,
    /// Action authorizer did not hold [`EvidenceAuthority::DeterministicRule`].
    #[error("model or observation authority cannot authorize a durable action")]
    UntrustedAuthorizer,
    /// Operation ID is already bound to a different binding hash.
    #[error("operation ID is already bound to different content")]
    BindingConflict,
    /// Operation ID was not found in the durable action log.
    #[error("durable action operation was not found")]
    NotFound,
    /// Requested transition or reconciliation is invalid from the current state.
    #[error("invalid durable action transition from {from:?}")]
    InvalidTransition {
        /// State of the operation before the rejected transition.
        from: DurableActionState,
    },
    /// Timestamp was zero or preceded the authorization timestamp.
    #[error("durable action timestamp is invalid")]
    InvalidTimestamp,
    /// Log lock or backing storage is unavailable.
    #[error("durable action log is unavailable")]
    Unavailable,
    /// JSON serialization or deserialization failed.
    #[error("durable action serialization failed")]
    Serialization,
    /// Journal hash chain or sequence verification failed at the reported sequence number.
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
