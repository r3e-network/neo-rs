//! Durable journal for Oracle `pending_queue` request recovery across restarts.

use std::collections::BTreeMap;
use std::path::Path;

use neo_primitives::durable_fs::{JsonlJournal, OpenError};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Persisted record representing an in-flight Oracle request awaiting threshold signatures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingOracleRecord {
    /// On-chain Oracle request identifier.
    pub(crate) request_id: u64,
    /// Original request URL (re-validated against SSRF on recovery).
    pub(crate) url: String,
    /// Serialized unsigned response transaction bytes.
    pub(crate) tx_bytes: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum JournalOp {
    Put(PendingOracleRecord),
    Remove { request_id: u64 },
}

/// Thread-safe append-only recovery journal for pending Oracle requests.
pub(crate) struct PendingOracleJournal {
    inner: Mutex<(JsonlJournal, BTreeMap<u64, PendingOracleRecord>)>,
}

impl std::fmt::Debug for PendingOracleJournal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingOracleJournal")
            .field("pending", &self.inner.lock().1.len())
            .finish()
    }
}

impl PendingOracleJournal {
    /// Opens or creates the Oracle pending journal and replays unfinished requests.
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        let mut items = BTreeMap::new();
        let journal = JsonlJournal::open(path, |op: JournalOp| {
            match op {
                JournalOp::Put(rec) => {
                    items.insert(rec.request_id, rec);
                }
                JournalOp::Remove { request_id } => {
                    items.remove(&request_id);
                }
            }
            Ok::<(), std::convert::Infallible>(())
        })
        .map_err(|e: OpenError<std::convert::Infallible>| {
            format!("open {}: {e}", path.display())
        })?;
        Ok(Self {
            inner: Mutex::new((journal, items)),
        })
    }

    /// Persists an in-flight Oracle request via `fsync`.
    pub(crate) fn record(&self, rec: PendingOracleRecord) -> Result<(), String> {
        let mut guard = self.inner.lock();
        let op = JournalOp::Put(rec.clone());
        guard.0.append(&op).map_err(|e| e.to_string())?;
        guard.1.insert(rec.request_id, rec);
        Ok(())
    }

    /// Marks an Oracle request completed or expired.
    pub(crate) fn remove(&self, request_id: u64) -> Result<(), String> {
        let mut guard = self.inner.lock();
        let op = JournalOp::Remove { request_id };
        guard.0.append(&op).map_err(|e| e.to_string())?;
        guard.1.remove(&request_id);
        Ok(())
    }

    /// Returns whether `request_id` is currently tracked as unresolved in the journal.
    #[must_use]
    pub(crate) fn contains(&self, request_id: u64) -> bool {
        self.inner.lock().1.contains_key(&request_id)
    }

    /// Returns all currently unresolved Oracle requests in ascending `request_id` order.
    #[must_use]
    pub(crate) fn pending_records(&self) -> Vec<PendingOracleRecord> {
        self.inner.lock().1.values().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oracle_pending_journal_recovers_only_unresolved_requests() {
        let dir =
            std::env::temp_dir().join(format!("neo-oracle-pending-journal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("oracle-pending.log");
        {
            let j = PendingOracleJournal::open(&path).expect("open");
            j.record(PendingOracleRecord {
                request_id: 7,
                url: "https://example.org/a".to_string(),
                tx_bytes: vec![1, 2, 3],
            })
            .expect("rec 7");
            j.record(PendingOracleRecord {
                request_id: 8,
                url: "https://example.org/b".to_string(),
                tx_bytes: vec![4, 5],
            })
            .expect("rec 8");
            j.remove(7).expect("remove 7");
        }
        let reopened = PendingOracleJournal::open(&path).expect("reopen");
        let pending = reopened.pending_records();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].request_id, 8);
        drop(reopened);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
