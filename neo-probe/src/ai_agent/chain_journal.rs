//! Hash-chained, rotated JSONL journal shared by the audit, action and
//! durable-action stores.
//!
//! Every line is a [`ChainedRecord`]: it carries its global `sequence`, the
//! hash of its predecessor and its own hash, so all retained files form one
//! verifiable SHA-256 chain. The journal owns the open / verify / rotate /
//! append sequence; a store contributes its record type, a replay hook for its
//! own state, and its error enum. The active file is a
//! [`JsonlJournal`], which owns the JSON-lines format and the tail repair.

use crate::ai_agent::store_files::{StoreFileError, discover_generations, generation_path};
use neo_primitives::durable_fs::{AppendError, JsonlJournal};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// `previous_hash` of the very first record of a journal.
pub(crate) const GENESIS_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";
/// Rotate once the active file reaches this many bytes (16 MiB).
pub(crate) const DEFAULT_ROTATE_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// Rotate once the active file holds this many records.
pub(crate) const DEFAULT_ROTATE_MAX_ENTRIES: u64 = 100_000;
/// Number of rotated generations retained on disk (`.1` is the most recent).
pub(crate) const DEFAULT_ROTATE_GENERATIONS: u32 = 2;

/// Rotation thresholds and retention count of a chained journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RotationPolicy {
    /// Rotate once the active file reaches this many bytes.
    pub max_bytes: u64,
    /// Rotate once the active file holds this many records (checkpoint included).
    pub max_entries: u64,
    /// Number of rotated generations retained on disk; `.1` is the most recent.
    pub generations: u32,
}

impl Default for RotationPolicy {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_ROTATE_MAX_BYTES,
            max_entries: DEFAULT_ROTATE_MAX_ENTRIES,
            generations: DEFAULT_ROTATE_GENERATIONS,
        }
    }
}

impl RotationPolicy {
    fn is_valid(self) -> bool {
        self.generations != 0
            && self.generations < u32::MAX
            && self.max_bytes != 0
            && self.max_entries != 0
    }
}

/// Rotation checkpoint opening a fresh journal file. `previous_tail_hash` carries the
/// `entry_hash` of the final entry of the previous generation file and must mirror
/// the entry's `previous_hash`, keeping the hash chain continuous across files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RotationCheckpoint {
    pub(crate) previous_tail_hash: String,
}

/// Rotation knobs shared by [`crate::ai_agent::action_store::DurableActionStore`] and
/// [`crate::ai_agent::durable_actions::DurableActionLog`], which run on the same rotated,
/// hash-chained journal layout.
///
/// The journal rotates once the active file reaches the byte or entry threshold
/// (16 MiB / 100_000 entries by default). On rotation the active file is renamed to
/// `<path>.1` — up to `generations` (default 2) rotated copies are retained, `.1`
/// being the most recent — and the new active file opens with a *rotation checkpoint*
/// entry whose `previous_hash` and carried `previous_tail_hash` equal the final entry
/// hash of the previous generation, keeping the SHA-256 chain continuous across
/// files. Opening re-verifies every retained generation and fails closed on
/// corruption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotatingJournalOptions {
    /// Rotate once the active file reaches this many bytes.
    pub rotate_max_bytes: u64,
    /// Rotate once the active file holds this many journal entries (checkpoint included).
    pub rotate_max_entries: u64,
    /// Number of rotated generations retained on disk; `.1` is the most recent.
    pub generations: u32,
}

impl Default for RotatingJournalOptions {
    fn default() -> Self {
        RotationPolicy::default().into()
    }
}

impl From<RotationPolicy> for RotatingJournalOptions {
    fn from(policy: RotationPolicy) -> Self {
        Self {
            rotate_max_bytes: policy.max_bytes,
            rotate_max_entries: policy.max_entries,
            generations: policy.generations,
        }
    }
}

impl RotatingJournalOptions {
    pub(crate) fn rotation_policy(&self) -> RotationPolicy {
        RotationPolicy {
            max_bytes: self.rotate_max_bytes,
            max_entries: self.rotate_max_entries,
            generations: self.generations,
        }
    }
}

/// One JSONL line of a [`ChainJournal`].
pub(crate) trait ChainedRecord: Serialize + DeserializeOwned + Sized {
    /// The store's own error type.
    type Error: StoreFileError;

    /// The only schema version the store accepts on replay.
    const SCHEMA_VERSION: u16;

    fn schema_version(&self) -> u16;
    fn sequence(&self) -> u64;
    fn previous_hash(&self) -> &str;
    /// The recorded self-hash; set by [`ChainJournal::append`].
    fn hash(&self) -> &str;
    fn set_hash(&mut self, hash: String);
    /// Hash of everything but [`Self::hash`].
    fn compute_hash(&self) -> Result<String, Self::Error>;
    /// The checkpoint opening a fresh file, linked to `tail_hash` at `sequence`.
    fn rotation_checkpoint(sequence: u64, tail_hash: &str) -> Result<Self, Self::Error>;
    /// The previous generation's tail hash a checkpoint carries; `None` for
    /// payload records. It must mirror [`Self::previous_hash`].
    fn carried_tail_hash(&self) -> Option<&str>;
    /// Whether the record carries a store payload; a checkpoint never does.
    fn carries_payload(&self) -> bool;

    fn is_checkpoint(&self) -> bool {
        self.carried_tail_hash().is_some()
    }
}

/// Active-file state of a rotated hash-chained journal.
#[derive(Debug)]
pub(crate) struct ChainJournal {
    path: PathBuf,
    file: JsonlJournal,
    policy: RotationPolicy,
    /// Size of the active journal file in bytes.
    file_bytes: u64,
    /// Records in the active file, including its leading rotation checkpoint.
    file_entries: u64,
    /// Global record count across all retained generations (checkpoints included).
    total_entries: u64,
    /// Hash of the most recent record, or the genesis hash when empty.
    tail_hash: String,
    /// True after active -> `.1` rename until the linking checkpoint is written.
    needs_checkpoint: bool,
}

impl ChainJournal {
    /// Opens (or creates) the journal at `path` and replays every retained
    /// record through `replay`.
    ///
    /// Fails closed when any retained generation or the cross-file checkpoint
    /// chain is broken. `replay` receives each verified record together with
    /// `history_pruned`, which is set when the retained history begins with a
    /// checkpoint because older generations were pruned by retention. If a
    /// previous rotation was interrupted between the rename and the checkpoint
    /// write (the active file is missing or empty while generations remain), the
    /// active file is re-created with the checkpoint linking to the retained tail.
    pub(crate) fn open<R, F>(
        path: &Path,
        policy: RotationPolicy,
        mut replay: F,
    ) -> Result<Self, R::Error>
    where
        R: ChainedRecord,
        F: FnMut(&R, bool) -> Result<(), R::Error>,
    {
        if !policy.is_valid() {
            return Err(R::Error::invalid_options());
        }
        // Also repairs a torn trailing record before the file is replayed.
        let file = JsonlJournal::create(path).map_err(|_| R::Error::unavailable())?;
        // Chronological order: oldest retained generation first, active file last.
        let mut files: Vec<PathBuf> = discover_generations(path).into_iter().rev().collect();
        let active_bytes = if path.exists() {
            std::fs::metadata(path)
                .map_err(|_| R::Error::unavailable())?
                .len()
        } else {
            0
        };
        if active_bytes > 0 {
            files.push(path.to_path_buf());
        }
        let mut tail_hash = GENESIS_HASH.to_owned();
        let mut total_entries = 0u64;
        let mut active_file_entries = 0u64;
        // Set once the retained history begins with a checkpoint because older
        // generations were pruned; it then holds for every later file too, since
        // an operation's earlier entries may lie in any pruned generation.
        let mut history_pruned = false;
        for (index, file_path) in files.iter().enumerate() {
            let records = read_records::<R>(file_path)?;
            if records.is_empty() {
                // Retained generation files are never empty: they were fully
                // synced before being rotated. An empty file indicates corruption.
                return Err(R::Error::broken(total_entries));
            }
            let first_retained = index == 0;
            if first_retained {
                // The first retained record of an operation then acts as its anchor.
                history_pruned = records[0].is_checkpoint();
            }
            if index + 1 == files.len() && active_bytes > 0 {
                active_file_entries = records.len() as u64;
            }
            for (position, record) in records.iter().enumerate() {
                verify_record(
                    record,
                    position == 0,
                    first_retained,
                    &tail_hash,
                    total_entries,
                )?;
                tail_hash = record.hash().to_owned();
                total_entries = record
                    .sequence()
                    .checked_add(1)
                    .ok_or_else(|| R::Error::broken(record.sequence()))?;
                replay(record, history_pruned)?;
            }
        }
        let mut journal = Self {
            path: path.to_path_buf(),
            file,
            policy,
            file_bytes: active_bytes,
            file_entries: active_file_entries,
            total_entries,
            tail_hash,
            needs_checkpoint: false,
        };
        if active_bytes == 0 && !files.is_empty() {
            // A rotation was interrupted between the rename and the checkpoint
            // write: re-create the active file with the linking checkpoint.
            let checkpoint = journal.rotation_checkpoint::<R>()?;
            replay(&checkpoint, history_pruned)?;
        }
        Ok(journal)
    }

    /// Sequence the next record takes.
    pub(crate) fn next_sequence(&self) -> u64 {
        self.total_entries
    }

    /// Hash the next record links to.
    pub(crate) fn tail_hash(&self) -> &str {
        &self.tail_hash
    }

    /// Rotates the active file once it reached a rotation threshold.
    /// Returns the written checkpoint record if one was appended.
    pub(crate) fn rotate_if_full<R: ChainedRecord>(&mut self) -> Result<Option<R>, R::Error> {
        if self.needs_checkpoint {
            return self.rotation_checkpoint::<R>().map(Some);
        }
        if self.file_entries > 0
            && (self.file_entries >= self.policy.max_entries
                || self.file_bytes >= self.policy.max_bytes)
        {
            return self.rotate::<R>().map(Some);
        }
        Ok(None)
    }

    /// Renames the active file to `<path>.1` and opens the fresh active file
    /// with the checkpoint linking it to the retained tail.
    pub(crate) fn rotate<R: ChainedRecord>(&mut self) -> Result<R, R::Error> {
        self.shift_generations::<R::Error>()?;
        self.rotation_checkpoint::<R>()
    }

    /// Appends the checkpoint that links the active file to the retained tail.
    pub(crate) fn rotation_checkpoint<R: ChainedRecord>(&mut self) -> Result<R, R::Error> {
        let mut checkpoint = R::rotation_checkpoint(self.total_entries, &self.tail_hash)?;
        self.append(&mut checkpoint)?;
        Ok(checkpoint)
    }

    /// Renames the active file to generation `.1`, shifts the retained
    /// generations down one slot, drops anything past the retention count, and
    /// installs a fresh empty active file.
    fn shift_generations<E: StoreFileError>(&mut self) -> Result<(), E> {
        self.file.sync().map_err(|_| E::unavailable())?;
        // Close the active handle so the rename is portable across platforms.
        self.file.close();
        let mut renamed_active = false;
        let shift_result = (|| {
            // Drop generations beyond the retention count (e.g. after the policy shrank).
            let max_keep = self.policy.generations;
            for candidate in discover_generations(&self.path) {
                let gen_num = candidate
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|s| s.rsplit('.').next())
                    .and_then(|s| s.parse::<u32>().ok());
                if gen_num.is_some_and(|g| g > max_keep) {
                    std::fs::remove_file(candidate).map_err(|_| E::unavailable())?;
                }
            }
            // Drop the oldest retained generation and shift the remaining ones down.
            let generations = self.policy.generations;
            let oldest = generation_path(&self.path, generations);
            if oldest.exists() {
                std::fs::remove_file(oldest).map_err(|_| E::unavailable())?;
            }
            for generation in (2..=generations).rev() {
                let from = generation_path(&self.path, generation - 1);
                if from.exists() {
                    std::fs::rename(&from, generation_path(&self.path, generation))
                        .map_err(|_| E::unavailable())?;
                }
            }
            std::fs::rename(&self.path, generation_path(&self.path, 1))
                .map_err(|_| E::unavailable())?;
            renamed_active = true;
            self.file_bytes = 0;
            self.file_entries = 0;
            self.needs_checkpoint = true;
            neo_primitives::durable_fs::sync_parent_directory(&self.path)
                .map_err(|_| E::unavailable())?;
            self.file.reopen().map_err(|_| E::unavailable())?;
            Ok::<(), E>(())
        })();
        if let Err(err) = shift_result {
            if renamed_active {
                self.file_bytes = 0;
                self.file_entries = 0;
                self.needs_checkpoint = true;
            }
            let _ = self.file.reopen();
            return Err(err);
        }
        Ok(())
    }

    /// Hashes `record`, appends it to the active file and synchronizes it.
    pub(crate) fn append<R: ChainedRecord>(&mut self, record: &mut R) -> Result<(), R::Error> {
        if self.needs_checkpoint && !record.is_checkpoint() {
            return Err(R::Error::unavailable());
        }
        let next_total = record
            .sequence()
            .checked_add(1)
            .ok_or_else(|| R::Error::broken(record.sequence()))?;
        let hash = record.compute_hash()?;
        record.set_hash(hash);
        let written = self.file.append(record).map_err(|error| match error {
            AppendError::Encode(_) => R::Error::serialization(),
            AppendError::Io(_) => R::Error::unavailable(),
            _ => R::Error::unavailable(),
        })?;
        self.file_bytes += written as u64;
        self.file_entries += 1;
        self.total_entries = next_total;
        self.tail_hash = record.hash().to_owned();
        if record.is_checkpoint() {
            self.needs_checkpoint = false;
        }
        Ok(())
    }
}

/// Verifies `record` as part of the global chain.
///
/// Every file after the chronologically oldest retained one must open with a
/// rotation checkpoint whose carried hash equals the running tail; the oldest
/// may anchor on a checkpoint whose predecessor was pruned by retention, so its
/// link cannot be re-verified.
fn verify_record<R: ChainedRecord>(
    record: &R,
    first_in_file: bool,
    first_retained: bool,
    tail_hash: &str,
    total_entries: u64,
) -> Result<(), R::Error> {
    let broken = || R::Error::broken(record.sequence());
    if record.schema_version() != R::SCHEMA_VERSION {
        return Err(R::Error::unsupported_version(record.schema_version()));
    }
    if first_in_file && !first_retained && !record.is_checkpoint() {
        // Chain discontinuity: a rotated file must open with a checkpoint.
        return Err(broken());
    }
    if record.is_checkpoint()
        && (!first_in_file
            || record.carries_payload()
            || record.carried_tail_hash() != Some(record.previous_hash()))
    {
        return Err(broken());
    }
    let anchored = first_in_file && first_retained && record.is_checkpoint();
    if anchored
        && (record.sequence() == 0
            || record.sequence() == u64::MAX
            || !crate::ai_agent::store_files::valid_hash(record.previous_hash()))
    {
        return Err(broken());
    }
    if !anchored && (record.sequence() != total_entries || record.previous_hash() != tail_hash) {
        return Err(broken());
    }
    if record.compute_hash()? != record.hash() {
        return Err(broken());
    }
    Ok(())
}

/// Maximum size read from a single chained journal file (64 MiB).
const MAX_CHAIN_JOURNAL_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Verifies every retained generation and the active file read-only without
/// repairing or creating files. Returns the total number of verified records.
pub(crate) fn verify_files<R: ChainedRecord>(path: &Path) -> Result<usize, R::Error> {
    let mut files: Vec<PathBuf> = discover_generations(path).into_iter().rev().collect();
    if path.exists() {
        let len = std::fs::metadata(path)
            .map_err(|_| R::Error::unavailable())?
            .len();
        if len > 0 {
            files.push(path.to_path_buf());
        }
    }
    if files.is_empty() {
        if !path.exists() {
            return Err(R::Error::unavailable());
        }
        return Ok(0);
    }
    let mut tail_hash = GENESIS_HASH.to_owned();
    let mut total_entries = 0u64;
    let mut count = 0usize;
    for (index, file_path) in files.iter().enumerate() {
        let records = read_records::<R>(file_path)?;
        if records.is_empty() {
            return Err(R::Error::broken(total_entries));
        }
        let first_retained = index == 0;
        for (position, record) in records.iter().enumerate() {
            verify_record(
                record,
                position == 0,
                first_retained,
                &tail_hash,
                total_entries,
            )?;
            tail_hash = record.hash().to_owned();
            total_entries = record
                .sequence()
                .checked_add(1)
                .ok_or_else(|| R::Error::broken(record.sequence()))?;
            count += 1;
        }
    }
    Ok(count)
}

/// Reads the JSONL records of a single journal file (empty when it does not exist).
pub(crate) fn read_records<R: ChainedRecord>(path: &Path) -> Result<Vec<R>, R::Error> {
    use std::io::Read as _;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file = std::fs::File::open(path).map_err(|_| R::Error::unavailable())?;
    if let Ok(meta) = file.metadata()
        && meta.len() > MAX_CHAIN_JOURNAL_FILE_BYTES
    {
        return Err(R::Error::unavailable());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CHAIN_JOURNAL_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| R::Error::unavailable())?;
    if bytes.len() as u64 > MAX_CHAIN_JOURNAL_FILE_BYTES {
        return Err(R::Error::unavailable());
    }
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).map_err(|_| R::Error::serialization()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::Crypto;

    #[derive(Debug, PartialEq, Eq)]
    struct TestErr(&'static str);
    impl StoreFileError for TestErr {
        fn unavailable() -> Self {
            Self("unavailable")
        }
        fn serialization() -> Self {
            Self("serialization")
        }
        fn invalid_options() -> Self {
            Self("invalid_options")
        }
        fn broken(_seq: u64) -> Self {
            Self("broken")
        }
        fn unsupported_version(_v: u16) -> Self {
            Self("unsupported_version")
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct TestRec {
        seq: u64,
        prev: String,
        hash: String,
        checkpoint: bool,
        payload: Option<String>,
    }

    impl ChainedRecord for TestRec {
        type Error = TestErr;
        const SCHEMA_VERSION: u16 = 1;
        fn schema_version(&self) -> u16 {
            1
        }
        fn sequence(&self) -> u64 {
            self.seq
        }
        fn previous_hash(&self) -> &str {
            &self.prev
        }
        fn hash(&self) -> &str {
            &self.hash
        }
        fn set_hash(&mut self, hash: String) {
            self.hash = hash;
        }
        fn compute_hash(&self) -> Result<String, Self::Error> {
            let input = format!(
                "{}|{}|{}|{:?}",
                self.seq, self.prev, self.checkpoint, self.payload
            );
            Ok(neo_cryptography::Hex::encode(Crypto::sha256(
                input.as_bytes(),
            )))
        }
        fn is_checkpoint(&self) -> bool {
            self.checkpoint
        }
        fn carries_payload(&self) -> bool {
            self.payload.is_some()
        }
        fn carried_tail_hash(&self) -> Option<&str> {
            self.checkpoint.then_some(self.prev.as_str())
        }
        fn rotation_checkpoint(seq: u64, tail_hash: &str) -> Result<Self, Self::Error> {
            Ok(Self {
                seq,
                prev: tail_hash.to_owned(),
                hash: String::new(),
                checkpoint: true,
                payload: None,
            })
        }
    }

    #[test]
    fn needs_checkpoint_blocks_non_checkpoint_and_recovers_chain() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal.jsonl");
        let policy = RotationPolicy {
            max_bytes: u64::MAX,
            max_entries: 1,
            generations: 2,
        };
        let mut journal = ChainJournal::open::<TestRec, _>(&path, policy, |_, _| Ok(())).unwrap();
        let mut first = TestRec {
            seq: 0,
            prev: GENESIS_HASH.to_owned(),
            hash: String::new(),
            checkpoint: false,
            payload: Some("a".to_owned()),
        };
        journal.append(&mut first).unwrap();
        // Shift generations without writing the checkpoint, simulating post-rename failure.
        journal.shift_generations::<TestErr>().unwrap();
        assert!(journal.needs_checkpoint);

        let mut bad = TestRec {
            seq: journal.next_sequence(),
            prev: journal.tail_hash().to_owned(),
            hash: String::new(),
            checkpoint: false,
            payload: Some("b".to_owned()),
        };
        assert_eq!(journal.append(&mut bad), Err(TestErr("unavailable")));

        journal.rotate_if_full::<TestRec>().unwrap();
        assert!(!journal.needs_checkpoint);
        let mut next = TestRec {
            seq: journal.next_sequence(),
            prev: journal.tail_hash().to_owned(),
            hash: String::new(),
            checkpoint: false,
            payload: Some("c".to_owned()),
        };
        journal.append(&mut next).unwrap();
        drop(journal);

        let mut count = 0usize;
        ChainJournal::open::<TestRec, _>(&path, policy, |_, _| {
            count += 1;
            Ok(())
        })
        .expect("reopen must verify intact chain");
        assert_eq!(count, 3);
    }

    #[test]
    fn rejects_bad_checkpoints() {
        let valid_prev = "ab".repeat(32);
        let mut anchored = TestRec::rotation_checkpoint(5, &valid_prev).unwrap();
        anchored.hash = anchored.compute_hash().unwrap();
        assert!(verify_record(&anchored, true, true, GENESIS_HASH, 0).is_ok());
        // Mid-file checkpoint must be rejected even with matching sequence/prev.
        assert!(verify_record(&anchored, false, false, &valid_prev, 5).is_err());

        let mut seq_zero = TestRec::rotation_checkpoint(0, &valid_prev).unwrap();
        seq_zero.hash = seq_zero.compute_hash().unwrap();
        assert!(verify_record(&seq_zero, true, true, GENESIS_HASH, 0).is_err());

        let mut zero_prev = TestRec::rotation_checkpoint(5, GENESIS_HASH).unwrap();
        zero_prev.hash = zero_prev.compute_hash().unwrap();
        assert!(verify_record(&zero_prev, true, true, GENESIS_HASH, 0).is_err());

        let mut max_seq = TestRec::rotation_checkpoint(u64::MAX, &valid_prev).unwrap();
        max_seq.hash = max_seq.compute_hash().unwrap();
        assert!(verify_record(&max_seq, true, true, GENESIS_HASH, 0).is_err());
    }
}
