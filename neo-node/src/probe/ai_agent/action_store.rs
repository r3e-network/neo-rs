//! Durable append-only state for bounded diagnostic actions.

use crate::probe::ai_agent::chain_journal::ChainJournal;
use crate::probe::ai_agent::store_files::{
    StoreFileError, hash_json_value, unix_time_ms, valid_hash,
};
use crate::probe::ai_agent::{OperationId, OperationalAction};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use thiserror::Error;

const ACTION_STORE_SCHEMA_VERSION: u16 = 1;
pub(super) const MAX_RETAINED_TERMINAL_OPERATIONS: usize = 4_096;

impl ActionState {
    pub(super) fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Uncertain | Self::ReconciliationRequired | Self::Rejected
        )
    }
}

pub(super) fn prune_terminal_operations(
    operations: &mut BTreeMap<OperationId, ActionRecord>,
    max_terminal: usize,
) {
    if operations.len() <= max_terminal {
        return;
    }
    let mut terminal: Vec<(u64, OperationId)> = operations
        .iter()
        .filter(|(_, record)| record.state.is_terminal())
        .map(|(id, record)| (record.updated_at_unix_ms, id.clone()))
        .collect();
    if terminal.len() <= max_terminal {
        return;
    }
    let to_remove = terminal.len() - max_terminal;
    terminal.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, id) in terminal.into_iter().take(to_remove) {
        operations.remove(&id);
    }
}

pub use crate::probe::ai_agent::chain_journal::RotatingJournalOptions as ActionStoreOptions;

/// Immutable binding between a diagnostic action request and its supporting evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionBinding {
    schema_version: u16,
    /// Unique identifier for the durable operation.
    pub operation_id: OperationId,
    /// Fixed operational action to execute.
    pub action: OperationalAction,
    /// Optional target identifier such as a transaction hash.
    pub target: Option<String>,
    /// Identifiers of the evidence records authorizing this action.
    pub evidence_ids: Vec<String>,
    /// SHA-256 content hashes matching `evidence_ids`.
    pub evidence_hashes: Vec<String>,
    /// Deterministic rule version that authorized the action.
    pub rule_version: String,
}

impl ActionBinding {
    /// Creates and validates a new action binding at the current schema version.
    pub fn new(
        operation_id: OperationId,
        action: OperationalAction,
        target: Option<String>,
        evidence_ids: Vec<String>,
        evidence_hashes: Vec<String>,
        rule_version: String,
    ) -> Result<Self, ActionStoreError> {
        let binding = Self {
            schema_version: ACTION_STORE_SCHEMA_VERSION,
            operation_id,
            action,
            target,
            evidence_ids,
            evidence_hashes,
            rule_version,
        };
        binding.validate()?;
        Ok(binding)
    }

    fn validate(&self) -> Result<(), ActionStoreError> {
        if self.schema_version != ACTION_STORE_SCHEMA_VERSION {
            return Err(ActionStoreError::UnsupportedVersion(self.schema_version));
        }
        if self.evidence_ids.is_empty()
            || self.evidence_ids.len() != self.evidence_hashes.len()
            || self
                .evidence_ids
                .iter()
                .any(|id| id.is_empty() || id.len() > 128)
            || self.evidence_hashes.iter().any(|hash| !valid_hash(hash))
            || self
                .target
                .as_ref()
                .is_some_and(|target| target.is_empty() || target.len() > 128)
            || self.rule_version.trim().is_empty()
            || self.rule_version.len() > 128
        {
            return Err(ActionStoreError::InvalidBinding);
        }
        Ok(())
    }

    fn content_hash(&self) -> Result<String, ActionStoreError> {
        self.validate()?;
        hash_value(self)
    }
}

/// Lifecycle states of a persisted diagnostic action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionState {
    /// Action was admitted and persisted prior to pre-effect auditing.
    Admitted,
    /// Action effect is currently executing.
    Running,
    /// Action effect and post-effect audit both completed.
    Completed,
    /// Runtime restarted while the action was running, leaving completion unknown.
    Uncertain,
    /// Action effect applied, but post-effect auditing failed.
    ReconciliationRequired,
    /// Action was rejected before or during effect execution.
    Rejected,
}

/// Outcome codes a rejection may carry.
const REJECTED_OUTCOME_CODES: [&str; 2] = ["pre_audit_failed", "effect_rejected"];

/// Outcome codes accepted for each legal state change, `None` when the change
/// itself is impossible. Drives both live transitions and journal replay.
fn transition_outcomes(from: ActionState, to: ActionState) -> Option<&'static [&'static str]> {
    Some(match (from, to) {
        (ActionState::Admitted, ActionState::Running) => &["running"],
        (ActionState::Admitted | ActionState::Running, ActionState::Rejected) => {
            &REJECTED_OUTCOME_CODES
        }
        (ActionState::Running, ActionState::Completed) => &["completed"],
        (ActionState::Running, ActionState::Uncertain) => &["completion_lost"],
        (ActionState::Running, ActionState::ReconciliationRequired) => {
            &["post_effect_audit_failed"]
        }
        _ => return None,
    })
}

/// Persisted snapshot of an admitted diagnostic action and its current state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionRecord {
    /// Bound action parameters and evidence references.
    pub binding: ActionBinding,
    /// Canonical hash of `binding` used for idempotency checks.
    pub binding_hash: String,
    /// Current lifecycle state of the action.
    pub state: ActionState,
    /// Unix timestamp in milliseconds of the last state transition.
    pub updated_at_unix_ms: u64,
    /// Machine-readable outcome code for the current state.
    pub outcome_code: String,
}

#[derive(Debug)]
struct StoreState {
    journal: ChainJournal,
    operations: BTreeMap<OperationId, ActionRecord>,
}

/// Durable hash-chained store tracking bounded diagnostic actions across restarts.
#[derive(Debug)]
pub struct DurableActionStore {
    state: Mutex<StoreState>,
}

/// Result of attempting to admit an [`ActionBinding`] into [`DurableActionStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitOutcome {
    /// Newly admitted action record persisted to the journal.
    Admitted(ActionRecord),
    /// Existing record returned idempotently for an identical binding hash.
    Existing(ActionRecord),
}

impl DurableActionStore {
    /// Opens (or creates) the store with default rotation options.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ActionStoreError> {
        Self::open_with_options(path, ActionStoreOptions::default())
    }

    /// Opens (or creates) the store with an explicit rotation policy.
    ///
    /// Fails closed (see [`ActionStoreOptions`]) when any retained generation or the
    /// cross-file checkpoint chain is broken. If a previous rotation was interrupted
    /// between the rename and the checkpoint write (the active file is missing or
    /// empty while generations remain), the active file is re-created with the
    /// checkpoint linking to the retained tail.
    pub fn open_with_options(
        path: impl AsRef<Path>,
        options: ActionStoreOptions,
    ) -> Result<Self, ActionStoreError> {
        let mut operations = BTreeMap::new();
        let journal = ChainJournal::open::<JournalEntry, _>(
            path.as_ref(),
            options.rotation_policy(),
            |entry, history_pruned| replay_entry(entry, history_pruned, &mut operations),
        )?;
        let store = Self {
            state: Mutex::new(StoreState {
                journal,
                operations,
            }),
        };
        store.recover_running()?;
        Ok(store)
    }

    /// Admits a new action binding or returns an existing record with the same hash.
    pub fn admit(
        &self,
        binding: ActionBinding,
        now_unix_ms: u64,
    ) -> Result<AdmitOutcome, ActionStoreError> {
        binding.validate()?;
        validate_timestamp(now_unix_ms)?;
        let binding_hash = binding.content_hash()?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| ActionStoreError::Unavailable)?;
        if let Some(existing) = state.operations.get(&binding.operation_id) {
            return if existing.binding_hash == binding_hash {
                Ok(AdmitOutcome::Existing(existing.clone()))
            } else {
                Err(ActionStoreError::BindingConflict)
            };
        }
        let record = ActionRecord {
            binding,
            binding_hash,
            state: ActionState::Admitted,
            updated_at_unix_ms: now_unix_ms,
            outcome_code: "admitted".to_owned(),
        };
        append(&mut state, record.clone())?;
        Ok(AdmitOutcome::Admitted(record))
    }

    /// Transitions an admitted action into [`ActionState::Running`].
    pub fn mark_running(
        &self,
        operation_id: &OperationId,
        now_unix_ms: u64,
    ) -> Result<ActionRecord, ActionStoreError> {
        self.transition(operation_id, ActionState::Running, "running", now_unix_ms)
    }

    /// Transitions a running action into [`ActionState::Completed`].
    pub fn mark_completed(
        &self,
        operation_id: &OperationId,
        now_unix_ms: u64,
    ) -> Result<ActionRecord, ActionStoreError> {
        self.transition(
            operation_id,
            ActionState::Completed,
            "completed",
            now_unix_ms,
        )
    }

    /// Transitions a running action into [`ActionState::Uncertain`] after lost completion.
    pub fn mark_uncertain(
        &self,
        operation_id: &OperationId,
        now_unix_ms: u64,
    ) -> Result<ActionRecord, ActionStoreError> {
        self.transition(
            operation_id,
            ActionState::Uncertain,
            "completion_lost",
            now_unix_ms,
        )
    }

    /// Transitions a running action into [`ActionState::ReconciliationRequired`].
    pub fn mark_reconciliation_required(
        &self,
        operation_id: &OperationId,
        now_unix_ms: u64,
    ) -> Result<ActionRecord, ActionStoreError> {
        self.transition(
            operation_id,
            ActionState::ReconciliationRequired,
            "post_effect_audit_failed",
            now_unix_ms,
        )
    }

    /// Rejects an admitted or running action with an allowed rejection `outcome_code`.
    pub fn reject(
        &self,
        operation_id: &OperationId,
        outcome_code: &'static str,
        now_unix_ms: u64,
    ) -> Result<ActionRecord, ActionStoreError> {
        if !REJECTED_OUTCOME_CODES.contains(&outcome_code) {
            return Err(ActionStoreError::InvalidOutcomeCode);
        }
        self.transition(
            operation_id,
            ActionState::Rejected,
            outcome_code,
            now_unix_ms,
        )
    }

    /// Returns the latest persisted record for `operation_id`, if any.
    pub fn query(
        &self,
        operation_id: &OperationId,
    ) -> Result<Option<ActionRecord>, ActionStoreError> {
        self.state
            .lock()
            .map(|state| state.operations.get(operation_id).cloned())
            .map_err(|_| ActionStoreError::Unavailable)
    }

    /// Moves the operation to `next` when that change is legal for its state.
    fn transition(
        &self,
        operation_id: &OperationId,
        next: ActionState,
        outcome_code: &str,
        now_unix_ms: u64,
    ) -> Result<ActionRecord, ActionStoreError> {
        validate_timestamp(now_unix_ms)?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| ActionStoreError::Unavailable)?;
        let mut record = state
            .operations
            .get(operation_id)
            .cloned()
            .ok_or(ActionStoreError::NotFound)?;
        if !transition_outcomes(record.state, next)
            .is_some_and(|codes| codes.contains(&outcome_code))
        {
            return Err(ActionStoreError::InvalidTransition(record.state));
        }
        record.state = next;
        record.updated_at_unix_ms = now_unix_ms;
        outcome_code.clone_into(&mut record.outcome_code);
        append(&mut state, record.clone())?;
        Ok(record)
    }

    fn recover_running(&self) -> Result<(), ActionStoreError> {
        let running = {
            let state = self
                .state
                .lock()
                .map_err(|_| ActionStoreError::Unavailable)?;
            state
                .operations
                .iter()
                .filter(|(_, record)| record.state == ActionState::Running)
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>()
        };
        for operation_id in running {
            self.mark_uncertain(&operation_id, unix_time_ms())?;
        }
        Ok(())
    }
}

fn hash_value(value: &impl Serialize) -> Result<String, ActionStoreError> {
    let hash = hash_json_value::<ActionStoreError>(value)?;
    if !valid_hash(&hash) {
        return Err(ActionStoreError::Serialization);
    }
    Ok(hash)
}

fn validate_timestamp(now_unix_ms: u64) -> Result<(), ActionStoreError> {
    if now_unix_ms == 0 {
        Err(ActionStoreError::InvalidTimestamp)
    } else {
        Ok(())
    }
}

/// Errors returned by [`DurableActionStore`] and [`ActionBinding`] operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ActionStoreError {
    /// Journal or binding schema version is not supported.
    #[error("unsupported action store schema version: {0}")]
    UnsupportedVersion(u16),
    /// Action binding fields failed validation.
    #[error("action binding is invalid")]
    InvalidBinding,
    /// Store rotation options are invalid.
    #[error("action store rotation options are invalid")]
    InvalidOptions,
    /// Operation ID already exists with different binding content.
    #[error("operation ID is already bound to different content")]
    BindingConflict,
    /// Requested operation ID was not found in the store.
    #[error("action operation was not found")]
    NotFound,
    /// Requested state transition is not permitted from the current state.
    #[error("invalid action transition from {0:?}")]
    InvalidTransition(ActionState),
    /// Rejection outcome code is not in the allowed set.
    #[error("action outcome code is invalid")]
    InvalidOutcomeCode,
    /// Provided Unix timestamp is zero or invalid.
    #[error("action timestamp is invalid")]
    InvalidTimestamp,
    /// Store lock or underlying file is unavailable.
    #[error("action store is unavailable")]
    Unavailable,
    /// JSON serialization or deserialization failed.
    #[error("action store serialization failed")]
    Serialization,
    /// Hash chain or sequence verification failed at the reported sequence number.
    #[error("action journal is broken at sequence {0}")]
    BrokenJournal(u64),
}

impl StoreFileError for ActionStoreError {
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

use journal::{JournalEntry, append, replay_entry};

#[cfg(test)]
mod tests;
