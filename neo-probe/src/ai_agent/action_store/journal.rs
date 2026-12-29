use super::*;
use crate::ai_agent::chain_journal::{ChainedRecord, RotationCheckpoint};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JournalEntry {
    pub(super) schema_version: u16,
    pub(super) sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rotation: Option<RotationCheckpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) record: Option<ActionRecord>,
    pub(super) previous_hash: String,
    pub(super) entry_hash: String,
}

impl ChainedRecord for JournalEntry {
    type Error = ActionStoreError;

    const SCHEMA_VERSION: u16 = ACTION_STORE_SCHEMA_VERSION;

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

    fn compute_hash(&self) -> Result<String, ActionStoreError> {
        // The hash material intentionally mirrors the pre-rotation field layout
        // so journals written by earlier versions keep verifying.
        #[derive(Serialize)]
        struct RecordHashMaterial<'a> {
            schema_version: u16,
            sequence: u64,
            record: &'a ActionRecord,
            previous_hash: &'a str,
        }
        #[derive(Serialize)]
        struct RotationHashMaterial<'a> {
            schema_version: u16,
            sequence: u64,
            rotation: &'a RotationCheckpoint,
            previous_hash: &'a str,
        }
        match (&self.rotation, &self.record) {
            (Some(rotation), None) => hash_value(&RotationHashMaterial {
                schema_version: self.schema_version,
                sequence: self.sequence,
                rotation,
                previous_hash: &self.previous_hash,
            }),
            (None, Some(record)) => hash_value(&RecordHashMaterial {
                schema_version: self.schema_version,
                sequence: self.sequence,
                record,
                previous_hash: &self.previous_hash,
            }),
            _ => Err(ActionStoreError::Serialization),
        }
    }

    fn rotation_checkpoint(sequence: u64, tail_hash: &str) -> Result<Self, ActionStoreError> {
        Ok(Self {
            schema_version: Self::SCHEMA_VERSION,
            sequence,
            rotation: Some(RotationCheckpoint {
                previous_tail_hash: tail_hash.to_owned(),
            }),
            record: None,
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
        self.record.is_some()
    }
}

/// Appends `record` as the next journal entry and makes it the operation's state.
pub(super) fn append(state: &mut StoreState, record: ActionRecord) -> Result<(), ActionStoreError> {
    let _ = state.journal.rotate_if_full::<JournalEntry>()?;
    let operation_id = record.binding.operation_id.clone();
    let mut entry = JournalEntry {
        schema_version: JournalEntry::SCHEMA_VERSION,
        sequence: state.journal.next_sequence(),
        rotation: None,
        record: Some(record),
        previous_hash: state.journal.tail_hash().to_owned(),
        entry_hash: String::new(),
    };
    state.journal.append(&mut entry)?;
    let record = entry.record.expect("record entries carry a record");
    state.operations.insert(operation_id, record);
    prune_terminal_operations(&mut state.operations, MAX_RETAINED_TERMINAL_OPERATIONS);
    Ok(())
}

/// Replays one verified entry into the operations map.
///
/// When `history_pruned` is set, the first retained entry of an operation may
/// be a transition instead of its admission (the admission entry was pruned);
/// the entry then anchors the operation and later entries are still validated.
pub(super) fn replay_entry(
    entry: &JournalEntry,
    history_pruned: bool,
    operations: &mut BTreeMap<OperationId, ActionRecord>,
) -> Result<(), ActionStoreError> {
    let Some(record) = entry.record.as_ref() else {
        return Ok(());
    };
    record.binding.validate()?;
    if record.binding_hash != record.binding.content_hash()?
        || record.updated_at_unix_ms == 0
        || record.outcome_code.is_empty()
    {
        return Err(ActionStoreError::BrokenJournal(entry.sequence));
    }
    let id = record.binding.operation_id.clone();
    // A later record must extend the operation's previous one legally; the first
    // one must be its admission unless that was pruned by retention.
    let legal_change = match operations.get(&id) {
        Some(previous) => {
            previous.binding == record.binding
                && previous.binding_hash == record.binding_hash
                && previous.updated_at_unix_ms <= record.updated_at_unix_ms
                && transition_outcomes(previous.state, record.state)
                    .is_some_and(|codes| codes.contains(&record.outcome_code.as_str()))
        }
        None => {
            (record.state == ActionState::Admitted && record.outcome_code == "admitted")
                || history_pruned
        }
    };
    if !legal_change {
        return Err(ActionStoreError::BrokenJournal(entry.sequence));
    }
    operations.insert(id, record.clone());
    prune_terminal_operations(operations, MAX_RETAINED_TERMINAL_OPERATIONS);
    Ok(())
}
