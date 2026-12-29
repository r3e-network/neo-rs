use super::*;
use crate::ai_agent::chain_journal::{ChainedRecord, RotationCheckpoint};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ActionJournalEntry {
    pub(super) schema_version: u16,
    pub(super) sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rotation: Option<RotationCheckpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) snapshot: Option<DurableActionSnapshot>,
    pub(super) previous_hash: String,
    pub(super) entry_hash: String,
}

impl ChainedRecord for ActionJournalEntry {
    type Error = DurableActionError;

    const SCHEMA_VERSION: u16 = ACTION_LOG_SCHEMA_VERSION;

    fn schema_version(&self) -> u16 {
        self.schema_version
    }

    fn sequence(&self) -> u64 {
        self.sequence
    }

    fn previous_hash(&self) -> &str {
        &self.previous_hash
    }

    fn hash(&self) -> &str {
        &self.entry_hash
    }

    fn set_hash(&mut self, hash: String) {
        self.entry_hash = hash;
    }

    fn compute_hash(&self) -> Result<String, DurableActionError> {
        // The hash material intentionally mirrors the pre-rotation field layout
        // so journals written by earlier versions keep verifying.
        #[derive(Serialize)]
        struct RecordHashMaterial<'a> {
            schema_version: u16,
            sequence: u64,
            snapshot: &'a DurableActionSnapshot,
            previous_hash: &'a str,
        }
        #[derive(Serialize)]
        struct RotationHashMaterial<'a> {
            schema_version: u16,
            sequence: u64,
            rotation: &'a RotationCheckpoint,
            previous_hash: &'a str,
        }
        match (&self.rotation, &self.snapshot) {
            (Some(rotation), None) => hash_json_value(&RotationHashMaterial {
                schema_version: self.schema_version,
                sequence: self.sequence,
                rotation,
                previous_hash: &self.previous_hash,
            }),
            (None, Some(snapshot)) => hash_json_value(&RecordHashMaterial {
                schema_version: self.schema_version,
                sequence: self.sequence,
                snapshot,
                previous_hash: &self.previous_hash,
            }),
            _ => Err(DurableActionError::Serialization),
        }
    }

    fn rotation_checkpoint(sequence: u64, tail_hash: &str) -> Result<Self, DurableActionError> {
        Ok(Self {
            schema_version: Self::SCHEMA_VERSION,
            sequence,
            rotation: Some(RotationCheckpoint {
                previous_tail_hash: tail_hash.to_owned(),
            }),
            snapshot: None,
            previous_hash: tail_hash.to_owned(),
            entry_hash: String::new(),
        })
    }

    fn carried_tail_hash(&self) -> Option<&str> {
        self.rotation
            .as_ref()
            .map(|rotation| rotation.previous_tail_hash.as_str())
    }

    fn carries_payload(&self) -> bool {
        self.snapshot.is_some()
    }
}

/// Maximum retained operations in memory before oldest terminal records are pruned.
const MAX_RETAINED_OPERATIONS: usize = 65_536;

fn prune_terminal(
    operations: &mut BTreeMap<OperationId, DurableActionSnapshot>,
    incoming_id: &OperationId,
) {
    prune_terminal_with_cap(operations, incoming_id, MAX_RETAINED_OPERATIONS);
}

fn prune_terminal_with_cap(
    operations: &mut BTreeMap<OperationId, DurableActionSnapshot>,
    incoming_id: &OperationId,
    max_retained: usize,
) {
    if !operations.contains_key(incoming_id)
        && operations.len() >= max_retained
        && let Some(evict_id) = operations
            .iter()
            .filter(|(_, existing)| {
                matches!(
                    existing.state,
                    DurableActionState::Completed | DurableActionState::FailedBeforeEffect
                )
            })
            .min_by_key(|(id, existing)| (existing.updated_at_unix_ms, *id))
            .map(|(id, _)| id.clone())
    {
        operations.remove(&evict_id);
    }
}

/// Appends `snapshot` as the next journal entry and makes it the operation's state.
pub(super) fn append_snapshot(
    state: &mut DurableActionLogState,
    snapshot: DurableActionSnapshot,
) -> Result<(), DurableActionError> {
    let _ = state.journal.rotate_if_full::<ActionJournalEntry>()?;
    let operation_id = snapshot.binding.operation_id.clone();
    let mut entry = ActionJournalEntry {
        schema_version: ActionJournalEntry::SCHEMA_VERSION,
        sequence: state.journal.next_sequence(),
        rotation: None,
        snapshot: Some(snapshot),
        previous_hash: state.journal.tail_hash().to_owned(),
        entry_hash: String::new(),
    };
    state.journal.append(&mut entry)?;
    let snapshot = entry.snapshot.expect("record entries carry a snapshot");
    prune_terminal(&mut state.operations, &operation_id);
    state.operations.insert(operation_id, snapshot);
    Ok(())
}

/// Replays one verified entry into the operations map.
///
/// When `history_pruned` is set, the first retained entry of an operation may
/// be a transition instead of its admission (the admission entry was pruned);
/// the entry then anchors the operation and later entries are still validated.
pub(super) fn replay_entry(
    entry: &ActionJournalEntry,
    history_pruned: bool,
    operations: &mut BTreeMap<OperationId, DurableActionSnapshot>,
) -> Result<(), DurableActionError> {
    replay_entry_with_cap(entry, history_pruned, operations, MAX_RETAINED_OPERATIONS)
}

pub(super) fn replay_entry_with_cap(
    entry: &ActionJournalEntry,
    history_pruned: bool,
    operations: &mut BTreeMap<OperationId, DurableActionSnapshot>,
    max_retained: usize,
) -> Result<(), DurableActionError> {
    let Some(snapshot) = entry.snapshot.as_ref() else {
        return Ok(());
    };
    snapshot.binding.validate()?;
    if snapshot.binding_hash != snapshot.binding.binding_hash()?
        || snapshot.updated_at_unix_ms == 0
        || snapshot.outcome_code.is_empty()
    {
        return Err(DurableActionError::BrokenJournal(entry.sequence));
    }
    let operation_id = snapshot.binding.operation_id.clone();
    // A later entry must extend the operation's previous one legally; the first
    // one must be its admission unless that was pruned by retention.
    let legal_change = match operations.get(&operation_id) {
        Some(current) => {
            current.binding == snapshot.binding
                && current.binding_hash == snapshot.binding_hash
                && current.updated_at_unix_ms <= snapshot.updated_at_unix_ms
                && (transition_outcome(current.state, snapshot.state)
                    == Some(snapshot.outcome_code.as_str())
                    || matches!(
                        (
                            current.state,
                            snapshot.state,
                            snapshot.outcome_code.as_str()
                        ),
                        (
                            DurableActionState::EffectApplied,
                            DurableActionState::ReconciliationRequired,
                            INTERRUPTED_POST_AUDIT_OUTCOME
                        )
                    ))
        }
        None => {
            (snapshot.state == DurableActionState::AuthorizedReserved
                && snapshot.outcome_code == "authorized_reserved")
                || history_pruned
        }
    };
    if !legal_change {
        return Err(DurableActionError::BrokenJournal(entry.sequence));
    }
    prune_terminal_with_cap(operations, &operation_id, max_retained);
    operations.insert(operation_id, snapshot.clone());
    Ok(())
}
