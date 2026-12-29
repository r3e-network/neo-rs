use crate::ai_agent::chain_journal::{
    ChainJournal, ChainedRecord, DEFAULT_ROTATE_GENERATIONS, DEFAULT_ROTATE_MAX_BYTES,
    DEFAULT_ROTATE_MAX_ENTRIES, GENESIS_HASH, RotationPolicy,
};
use crate::ai_agent::store_files::{StoreFileError, hash_json_value, unix_time_ms, valid_hash};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub(crate) const AUDIT_SCHEMA_VERSION: u16 = 1;

/// Kind of diagnostic event recorded in the hash-chained audit log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditEventKind {
    /// Deterministic stall detection finished for an observation.
    DetectionCompleted,
    /// Advisory diagnosis request was submitted to a model provider.
    ModelRequested,
    /// Model diagnosis output passed schema, evidence, and policy validation.
    DiagnosisAccepted,
    /// Model diagnosis output was rejected by validation or policy.
    DiagnosisRejected,
    /// Model provider invocation failed before producing a valid response.
    ProviderFailed,
    /// A fixed operational action was evaluated but not executed.
    OperationalActionEvaluated,
    /// A fixed operational action was executed by the node runtime.
    OperationalActionExecuted,
    /// Rotation checkpoint written as the first event of a fresh journal file after
    /// rotation. Its `previous_hash` carries the `event_hash` of the final event of
    /// the previous generation file, keeping the hash chain continuous across files.
    RotationCheckpoint,
    /// A reversible autonomous defense lease was granted.
    DefenseLeaseGranted,
    /// A reversible autonomous defense lease was rolled back or expired.
    DefenseLeaseRolledBack,
    /// Closed-loop post-action outcome verification completed.
    OutcomeVerified,
    /// Crash post-mortem forensics were ingested into episodic memory.
    CrashPostmortemIngested,
}

/// Unsealed input parameters appended to an [`AuditLog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditInput {
    /// Unix timestamp in milliseconds when the audited event occurred.
    pub timestamp_unix_ms: u64,
    /// Category of diagnostic event being recorded.
    pub kind: AuditEventKind,
    /// Local chain height observed for the event.
    pub observed_height: u32,
    /// Identifiers of referenced evidence items.
    pub evidence_refs: Vec<String>,
    /// SHA-256 content hashes corresponding to `evidence_refs`.
    pub evidence_hashes: Vec<String>,
    /// Optional operational action name associated with this event.
    pub action: Option<String>,
    /// Optional target identifier or hash associated with the action.
    pub target_hash: Option<String>,
    /// Optional deterministic rule version authorizing the event.
    pub rule_version: Option<String>,
    /// Machine-readable outcome code for the audited operation.
    pub outcome_code: String,
}

/// Sealed, hash-chained audit record stored in an [`AuditLog`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditEvent {
    /// Audit record schema version.
    pub schema_version: u16,
    /// Monotonic sequence number within the audit chain.
    pub sequence: u64,
    /// Unix timestamp in milliseconds when the audited event occurred.
    pub timestamp_unix_ms: u64,
    /// Category of diagnostic event recorded.
    pub kind: AuditEventKind,
    /// Local chain height observed for the event.
    pub observed_height: u32,
    /// Identifiers of referenced evidence items.
    pub evidence_refs: Vec<String>,
    /// SHA-256 content hashes corresponding to `evidence_refs`.
    pub evidence_hashes: Vec<String>,
    /// Optional operational action name associated with this event.
    pub action: Option<String>,
    /// Optional target identifier or hash associated with the action.
    pub target_hash: Option<String>,
    /// Optional deterministic rule version authorizing the event.
    pub rule_version: Option<String>,
    /// Machine-readable outcome code for the audited operation.
    pub outcome_code: String,
    /// Hash of the preceding record (or genesis hash for sequence 0).
    pub previous_hash: String,
    /// Canonical SHA-256 digest sealing this audit event.
    pub event_hash: String,
}

impl AuditEvent {
    /// Chains `input` to `previous_hash` at `sequence` and seals it with its hash.
    fn from_input(
        input: AuditInput,
        sequence: u64,
        previous_hash: String,
    ) -> Result<Self, AuditError> {
        let mut event = Self {
            schema_version: AUDIT_SCHEMA_VERSION,
            sequence,
            timestamp_unix_ms: input.timestamp_unix_ms,
            kind: input.kind,
            observed_height: input.observed_height,
            evidence_refs: input.evidence_refs,
            evidence_hashes: input.evidence_hashes,
            action: input
                .action
                .map(|value| crate::ai_agent::taint::redact_secrets_in_text(&value)),
            target_hash: input
                .target_hash
                .map(|value| crate::ai_agent::taint::redact_secrets_in_text(&value)),
            rule_version: input.rule_version,
            outcome_code: input.outcome_code,
            previous_hash,
            event_hash: String::new(),
        };
        event.set_hash(event.compute_hash()?);
        Ok(event)
    }
}

/// Append-only, hash-chained audit log abstraction.
#[async_trait]
pub trait AuditLog: Send + Sync {
    /// Validates, seals, and appends a new audit event to the log.
    async fn append(&self, input: AuditInput) -> Result<AuditEvent, AuditError>;
    /// Returns recent audit events. Implementations may bound the returned history;
    /// see [`FileAuditLog`] for the windowed semantics of the file-backed log.
    async fn snapshot(&self) -> Result<Vec<AuditEvent>, AuditError>;
}

/// In-memory hash-chained [`AuditLog`] implementation for testing and disabled runtimes.
#[derive(Debug, Default)]
pub struct MemoryAuditLog {
    events: Mutex<Vec<AuditEvent>>,
}

#[async_trait]
impl AuditLog for MemoryAuditLog {
    async fn append(&self, input: AuditInput) -> Result<AuditEvent, AuditError> {
        validate_input(&input)?;
        let mut events = self.events.lock();
        let event = AuditEvent::from_input(
            input,
            events.len() as u64,
            events
                .last()
                .map_or_else(|| GENESIS_HASH.to_owned(), |event| event.event_hash.clone()),
        )?;
        events.push(event.clone());
        Ok(event)
    }

    async fn snapshot(&self) -> Result<Vec<AuditEvent>, AuditError> {
        Ok(self.events.lock().clone())
    }
}

/// Default rotation threshold in bytes for the active journal file (16 MiB).
pub const AUDIT_ROTATE_DEFAULT_MAX_BYTES: u64 = DEFAULT_ROTATE_MAX_BYTES;
/// Default rotation threshold in events for the active journal file.
pub const AUDIT_ROTATE_DEFAULT_MAX_EVENTS: u64 = DEFAULT_ROTATE_MAX_ENTRIES;
/// Default number of rotated generations retained on disk (`.1` is the most recent).
pub const AUDIT_ROTATE_DEFAULT_GENERATIONS: u32 = DEFAULT_ROTATE_GENERATIONS;
/// Default number of most recent events retained in memory for [`AuditLog::snapshot`].
pub const AUDIT_MEMORY_WINDOW_DEFAULT: usize = 10_000;

/// Rotation and memory-window policy for [`FileAuditLog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAuditLogOptions {
    /// Rotate once the active file reaches this many bytes.
    pub rotate_max_bytes: u64,
    /// Rotate once the active file holds this many events (checkpoint included).
    pub rotate_max_events: u64,
    /// Number of rotated generations retained on disk; `.1` is the most recent.
    pub generations: u32,
    /// Number of most recent events kept in memory and returned by `snapshot()`.
    pub memory_window: usize,
}

impl Default for FileAuditLogOptions {
    fn default() -> Self {
        Self {
            rotate_max_bytes: AUDIT_ROTATE_DEFAULT_MAX_BYTES,
            rotate_max_events: AUDIT_ROTATE_DEFAULT_MAX_EVENTS,
            generations: AUDIT_ROTATE_DEFAULT_GENERATIONS,
            memory_window: AUDIT_MEMORY_WINDOW_DEFAULT,
        }
    }
}

/// Hash-chained JSONL audit log that synchronizes each append before success.
///
/// # Rotation, checkpoints, and bounded memory
///
/// The journal is a rotated file with the layout described on
/// [`crate::ai_agent::ActionStoreOptions`]; the new active file begins with a *rotation
/// checkpoint* event ([`AuditEventKind::RotationCheckpoint`]) whose `previous_hash`
/// carries the `event_hash` of the final event of the previous generation file,
/// keeping the SHA-256 hash chain continuous across files.
///
/// Opening the log verifies every retained generation in chronological order and
/// fails closed on corruption: a tampered or truncated generation, or a checkpoint
/// whose carried hash does not match the previous generation's tail, is rejected with
/// [`AuditError::BrokenChain`] (malformed lines fail with [`AuditError::Serialization`]).
/// Only the chronologically oldest retained file may anchor on an unverifiable
/// checkpoint when older generations have already been pruned by retention.
///
/// Memory is bounded: opening keeps only the `memory_window` (default 10_000) most
/// recent events plus the chain tail hash and the global event count, so a
/// long-running node no longer holds the full history in memory.
#[derive(Debug)]
pub struct FileAuditLog {
    state: Arc<Mutex<FileAuditState>>,
}

#[derive(Debug)]
struct FileAuditState {
    journal: ChainJournal,
    /// Bounded window of the most recent events retained in memory.
    window: EventWindow,
}

/// The `capacity` most recent events, returned by [`AuditLog::snapshot`].
#[derive(Debug)]
struct EventWindow {
    capacity: usize,
    events: VecDeque<AuditEvent>,
}

impl EventWindow {
    fn push(&mut self, event: AuditEvent) {
        self.events.push_back(event);
        if self.events.len() > self.capacity {
            self.events.pop_front();
        }
    }
}

impl FileAuditLogOptions {
    fn rotation_policy(&self) -> RotationPolicy {
        RotationPolicy {
            max_bytes: self.rotate_max_bytes,
            max_entries: self.rotate_max_events,
            generations: self.generations,
        }
    }
}

impl FileAuditLog {
    /// Opens (or creates) the audit log with the default rotation policy.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, AuditError> {
        Self::open_with_options(path, FileAuditLogOptions::default())
    }

    /// Opens (or creates) the audit log with an explicit rotation policy.
    ///
    /// Fails closed (see the type-level documentation) when any retained generation
    /// or the cross-file checkpoint chain is broken. If a previous rotation was
    /// interrupted between the rename and the checkpoint write (the active file is
    /// missing or empty while generations remain), the active file is re-created with
    /// the checkpoint linking to the retained tail.
    pub fn open_with_options(
        path: impl AsRef<Path>,
        options: FileAuditLogOptions,
    ) -> Result<Self, AuditError> {
        if options.memory_window == 0 {
            return Err(AuditError::InvalidOptions);
        }
        let mut window = EventWindow {
            capacity: options.memory_window,
            events: VecDeque::new(),
        };
        let journal = ChainJournal::open::<AuditEvent, _>(
            path.as_ref(),
            options.rotation_policy(),
            |event, _| {
                window.push(event.clone());
                Ok(())
            },
        )?;
        Ok(Self {
            state: Arc::new(Mutex::new(FileAuditState { journal, window })),
        })
    }
}

#[async_trait]
impl AuditLog for FileAuditLog {
    async fn append(&self, input: AuditInput) -> Result<AuditEvent, AuditError> {
        validate_input(&input)?;
        let state = Arc::clone(&self.state);
        tokio::task::spawn_blocking(move || {
            let mut state = state.lock();
            if let Some(checkpoint) = state.journal.rotate_if_full::<AuditEvent>()? {
                state.window.push(checkpoint);
            }
            let mut event = AuditEvent::from_input(
                input,
                state.journal.next_sequence(),
                state.journal.tail_hash().to_owned(),
            )?;
            state.journal.append(&mut event)?;
            state.window.push(event.clone());
            Ok(event)
        })
        .await
        .map_err(|_| AuditError::Unavailable)?
    }

    /// Returns the bounded in-memory window of the journal.
    ///
    /// API semantics (changed with rotation support): at most `memory_window`
    /// (default 10_000) most recent events are returned — including the leading
    /// rotation checkpoint of the active file — instead of the full history. The
    /// window is a *suffix* of the global hash chain, so its first element generally
    /// does not start at sequence 0; older events remain on disk and are verified
    /// when the log is opened, but are no longer exposed through this API.
    async fn snapshot(&self) -> Result<Vec<AuditEvent>, AuditError> {
        let state = Arc::clone(&self.state);
        tokio::task::spawn_blocking(move || {
            Ok(state.lock().window.events.iter().cloned().collect())
        })
        .await
        .map_err(|_| AuditError::Unavailable)?
    }
}

impl ChainedRecord for AuditEvent {
    type Error = AuditError;

    const SCHEMA_VERSION: u16 = AUDIT_SCHEMA_VERSION;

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
        &self.event_hash
    }

    fn set_hash(&mut self, hash: String) {
        self.event_hash = hash;
    }

    fn compute_hash(&self) -> Result<String, AuditError> {
        #[derive(Serialize)]
        struct HashMaterial<'a> {
            schema_version: u16,
            sequence: u64,
            timestamp_unix_ms: u64,
            kind: AuditEventKind,
            observed_height: u32,
            evidence_refs: &'a [String],
            evidence_hashes: &'a [String],
            action: &'a Option<String>,
            target_hash: &'a Option<String>,
            rule_version: &'a Option<String>,
            outcome_code: &'a str,
            previous_hash: &'a str,
        }

        hash_json_value(&HashMaterial {
            schema_version: self.schema_version,
            sequence: self.sequence,
            timestamp_unix_ms: self.timestamp_unix_ms,
            kind: self.kind,
            observed_height: self.observed_height,
            evidence_refs: &self.evidence_refs,
            evidence_hashes: &self.evidence_hashes,
            action: &self.action,
            target_hash: &self.target_hash,
            rule_version: &self.rule_version,
            outcome_code: &self.outcome_code,
            previous_hash: &self.previous_hash,
        })
    }

    /// Checkpoints are internally generated (they do not pass input validation)
    /// and are regular chain events: they consume a sequence number and their
    /// `previous_hash` carries — hash-protected — the previous generation's final
    /// `event_hash`.
    fn rotation_checkpoint(sequence: u64, tail_hash: &str) -> Result<Self, AuditError> {
        Ok(Self {
            schema_version: Self::SCHEMA_VERSION,
            sequence,
            timestamp_unix_ms: unix_time_ms(),
            kind: AuditEventKind::RotationCheckpoint,
            observed_height: 0,
            evidence_refs: Vec::new(),
            evidence_hashes: Vec::new(),
            action: None,
            target_hash: None,
            rule_version: None,
            outcome_code: "rotation_checkpoint".to_owned(),
            previous_hash: tail_hash.to_owned(),
            event_hash: String::new(),
        })
    }

    fn carried_tail_hash(&self) -> Option<&str> {
        (self.kind == AuditEventKind::RotationCheckpoint).then_some(self.previous_hash.as_str())
    }

    fn carries_payload(&self) -> bool {
        self.kind != AuditEventKind::RotationCheckpoint
            || self.observed_height != 0
            || !self.evidence_refs.is_empty()
            || !self.evidence_hashes.is_empty()
            || self.action.is_some()
            || self.target_hash.is_some()
            || self.rule_version.is_some()
            || self.outcome_code != "rotation_checkpoint"
    }
}

#[async_trait]
impl<T: AuditLog + ?Sized> AuditLog for std::sync::Arc<T> {
    async fn append(&self, input: AuditInput) -> Result<AuditEvent, AuditError> {
        (**self).append(input).await
    }

    async fn snapshot(&self) -> Result<Vec<AuditEvent>, AuditError> {
        (**self).snapshot().await
    }
}

/// Verifies a hash-chained audit log and all retained rotated generations
/// (`.1`, `.2`, ...) read-only, returning the total verified event count.
pub fn verify_audit_log_files(path: impl AsRef<Path>) -> Result<usize, AuditError> {
    crate::ai_agent::chain_journal::verify_files::<AuditEvent>(path.as_ref())
}

/// Verifies schema version, sequence continuity, and SHA-256 hash links across `events`.
pub fn verify_audit_chain(events: &[AuditEvent]) -> Result<(), AuditError> {
    let mut previous_hash = GENESIS_HASH;
    for (expected_sequence, event) in events.iter().enumerate() {
        if event.schema_version != AUDIT_SCHEMA_VERSION {
            return Err(AuditError::UnsupportedVersion(event.schema_version));
        }
        if event.sequence != expected_sequence as u64 || event.previous_hash != previous_hash {
            return Err(AuditError::BrokenChain(event.sequence));
        }
        if event.kind == AuditEventKind::RotationCheckpoint
            && (event.sequence == 0 || event.carries_payload())
        {
            return Err(AuditError::BrokenChain(event.sequence));
        }
        if event.compute_hash()? != event.event_hash {
            return Err(AuditError::BrokenChain(event.sequence));
        }
        previous_hash = &event.event_hash;
    }
    Ok(())
}

/// Verifies internal schema version, monotonic sequence continuity,
/// `previous_hash` linkage, and SHA-256 self-hashes across a truncated tail
/// slice starting at any sequence number.
pub fn verify_audit_tail_chain(events: &[AuditEvent]) -> Result<(), AuditError> {
    let Some((first, rest)) = events.split_first() else {
        return Ok(());
    };
    if first.schema_version != AUDIT_SCHEMA_VERSION {
        return Err(AuditError::UnsupportedVersion(first.schema_version));
    }
    let valid_first_prev = if first.sequence == 0 {
        first.previous_hash == GENESIS_HASH
    } else {
        valid_hash(&first.previous_hash)
    };
    if first.sequence == u64::MAX || !valid_first_prev {
        return Err(AuditError::BrokenChain(first.sequence));
    }
    if first.kind == AuditEventKind::RotationCheckpoint
        && (first.sequence == 0 || first.carries_payload())
    {
        return Err(AuditError::BrokenChain(first.sequence));
    }
    if first.compute_hash()? != first.event_hash {
        return Err(AuditError::BrokenChain(first.sequence));
    }
    let mut expected_sequence = first.sequence.checked_add(1);
    let mut previous_hash = first.event_hash.as_str();
    for event in rest {
        if event.schema_version != AUDIT_SCHEMA_VERSION {
            return Err(AuditError::UnsupportedVersion(event.schema_version));
        }
        if event.sequence == u64::MAX
            || expected_sequence != Some(event.sequence)
            || event.previous_hash != previous_hash
        {
            return Err(AuditError::BrokenChain(event.sequence));
        }
        if event.kind == AuditEventKind::RotationCheckpoint && event.carries_payload() {
            return Err(AuditError::BrokenChain(event.sequence));
        }
        if event.compute_hash()? != event.event_hash {
            return Err(AuditError::BrokenChain(event.sequence));
        }
        expected_sequence = event.sequence.checked_add(1);
        previous_hash = event.event_hash.as_str();
    }
    Ok(())
}

fn validate_input(input: &AuditInput) -> Result<(), AuditError> {
    if input.kind == AuditEventKind::RotationCheckpoint
        || input.outcome_code.is_empty()
        || input.outcome_code.len() > 128
        || !input
            .outcome_code
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
        || input
            .evidence_refs
            .iter()
            .any(std::string::String::is_empty)
        || input.evidence_refs.len() != input.evidence_hashes.len()
        || input.evidence_hashes.iter().any(|hash| !valid_hash(hash))
        || input
            .action
            .as_ref()
            .is_some_and(|value| value.is_empty() || value.len() > 128)
        || input
            .target_hash
            .as_ref()
            .is_some_and(|value| value.is_empty() || value.len() > 128)
        || input
            .rule_version
            .as_ref()
            .is_some_and(|value| value.is_empty() || value.len() > 128)
    {
        return Err(AuditError::InvalidInput);
    }
    Ok(())
}

/// Errors returned by [`AuditLog`] operations and chain verification.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuditError {
    /// Audit input fields failed validation.
    #[error("audit input is invalid")]
    InvalidInput,
    /// Audit log rotation or memory-window options are invalid.
    #[error("audit log options are invalid")]
    InvalidOptions,
    /// Audit log lock or backing storage is unavailable.
    #[error("audit log is unavailable")]
    Unavailable,
    /// JSON serialization or deserialization of an audit event failed.
    #[error("audit event serialization failed")]
    Serialization,
    /// Audit event carries an unsupported schema version.
    #[error("unsupported audit schema version: {0}")]
    UnsupportedVersion(u16),
    /// Sequence number, previous-hash link, or event digest failed verification.
    #[error("audit hash chain is broken at sequence {0}")]
    BrokenChain(u64),
}

impl StoreFileError for AuditError {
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
        Self::BrokenChain(sequence)
    }
}

#[cfg(test)]
mod tests;
