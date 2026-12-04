//! Durable append-only state for bounded diagnostic actions.

use crate::chain_journal::ChainJournal;
use crate::store_files::{StoreFileError, hash_json_value, unix_time_ms, valid_hash};
use crate::{OperationId, OperationalAction};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use thiserror::Error;

const ACTION_STORE_SCHEMA_VERSION: u16 = 1;

pub use crate::chain_journal::RotatingJournalOptions as ActionStoreOptions;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionBinding {
    schema_version: u16,
    pub operation_id: OperationId,
    pub action: OperationalAction,
    pub target: Option<String>,
    pub evidence_ids: Vec<String>,
    pub evidence_hashes: Vec<String>,
    pub rule_version: String,
}

impl ActionBinding {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionState {
    Admitted,
    Running,
    Completed,
    Uncertain,
    ReconciliationRequired,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionRecord {
    pub binding: ActionBinding,
    pub binding_hash: String,
    pub state: ActionState,
    pub updated_at_unix_ms: u64,
    pub outcome_code: String,
}

#[derive(Debug)]
struct StoreState {
    journal: ChainJournal,
    operations: BTreeMap<OperationId, ActionRecord>,
}

#[derive(Debug)]
pub struct DurableActionStore {
    state: Mutex<StoreState>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitOutcome {
    Admitted(ActionRecord),
    Existing(ActionRecord),
}

impl DurableActionStore {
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

    pub fn mark_running(
        &self,
        operation_id: &OperationId,
        now_unix_ms: u64,
    ) -> Result<ActionRecord, ActionStoreError> {
        self.transition(operation_id, ActionState::Running, "running", now_unix_ms)
    }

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

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ActionStoreError {
    #[error("unsupported action store schema version: {0}")]
    UnsupportedVersion(u16),
    #[error("action binding is invalid")]
    InvalidBinding,
    #[error("action store rotation options are invalid")]
    InvalidOptions,
    #[error("operation ID is already bound to different content")]
    BindingConflict,
    #[error("action operation was not found")]
    NotFound,
    #[error("invalid action transition from {0:?}")]
    InvalidTransition(ActionState),
    #[error("action outcome code is invalid")]
    InvalidOutcomeCode,
    #[error("action timestamp is invalid")]
    InvalidTimestamp,
    #[error("action store is unavailable")]
    Unavailable,
    #[error("action store serialization failed")]
    Serialization,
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
