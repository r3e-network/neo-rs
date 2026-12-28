//! Durable operation journal and consensus-slot reservation.
//!
//! Anti-double-sign has to survive a restart: an in-memory map is erased by a
//! crash or an operator restart, after which the signer would happily sign a
//! second, *different* consensus message for a slot it already signed. This
//! module keeps the journal on disk as an append-only log of JSON records in
//! the enclave's sealed-data directory:
//!
//! * every state transition (`in_flight` → `succeeded`/`failed`) is appended
//!   and `fsync`ed before the signer hands out the result, so a completed
//!   operation is recoverable after a restart and is never re-signed;
//! * every record that belongs to a consensus slot carries the slot, so the
//!   slot → request binding is rebuilt on startup and a conflicting request
//!   for the same `(network, height, view, phase)` is refused;
//! * a torn trailing record (crash during `write`) is truncated on startup,
//!   never past a complete record; a corrupted record anywhere else fails the
//!   boot closed.
//!
//! The file format and repair rules belong to
//! [`neo_primitives::durable_fs::JsonlJournal`]; this module adds the
//! request-id and slot bookkeeping replayed on top of it.
//!
//! ## Consensus slot encoding
//!
//! The wire request ([`RemoteSignRequest`]) carries the network id but not the
//! consensus position. Consensus requests therefore carry the position in the
//! canonical payload: `SignPayload::Canonical` with an `encoding` of the form
//! `neo-consensus/<version>/<phase>` (for example
//! `neo-consensus/v1/commit`) whose bytes start with the big-endian block
//! height (4 bytes) followed by the view number (1 byte) and the message.
//! `SignPurpose::StateRoot` requests carry `encoding = "neo-state-root/v1"`
//! whose bytes start with the big-endian `root_index` (4 bytes), mapped to
//! `(network, root_index, 0, "state-root")`.
//! Payloads that do not carry a decodable position (for example a bare
//! [`SignPayload::Digest`]) stay protected by the durable request-id journal,
//! but cannot be slot-checked - the wire format does not expose the position.

use anyhow::{Context, Result};
use std::collections::VecDeque;

/// Maximum terminal request entries retained in the in-memory replay table.
const MAX_IN_MEMORY_JOURNAL_ENTRIES: usize = 65_536;
use crate::signing::{
    KeyRef, RemoteSignRejection, RemoteSignRequest, RemoteSignResponse, SignPayload, SignPurpose,
};
use neo_primitives::durable_fs::{JsonlJournal, OpenError, TailRepair};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use tracing::warn;

/// File name of the append-only journal inside the sealed-data directory.
pub const JOURNAL_FILE_NAME: &str = "operation-journal.log";

/// Prefix of the canonical encoding that carries a consensus position.
pub const CONSENSUS_ENCODING_PREFIX: &str = "neo-consensus";

/// Prefix of the canonical encoding that carries a StateRoot block index.
pub const STATE_ROOT_ENCODING_PREFIX: &str = "neo-state-root";

/// Bytes of consensus position carried by a slot-tagged canonical payload
/// (4-byte big-endian block height followed by the view number).
pub const CONSENSUS_POSITION_BYTES: usize = 5;

/// Bytes of StateRoot position carried by a slot-tagged canonical payload
/// (4-byte big-endian root index).
pub const STATE_ROOT_POSITION_BYTES: usize = 4;

/// The consensus position one signature authorizes.
///
/// A proposer legitimately signs several messages for the same
/// `(height, view)` (prepare, commit, ...), so the message phase is part of the
/// slot: two different payloads for the *same* `(network, height, view, phase)`
/// are an equivocation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ConsensusSlot {
    /// Neo network identifier.
    pub network_id: u32,
    /// Block height the message belongs to.
    pub block_height: u32,
    /// Consensus view number within the height.
    pub view_number: u8,
    /// Consensus message phase, e.g. `commit`.
    pub phase: String,
}

impl ConsensusSlot {
    /// Builds a slot explicitly.
    ///
    /// `commit` / `commit_block` / `commit_envelope` slots are height-only
    /// (`view_number = 0`) because dBFT 2.0 forbids committing conflicting
    /// blocks at the same height in any view.
    #[must_use]
    pub fn new(network_id: u32, block_height: u32, view_number: u8, phase: &str) -> Self {
        let phase = phase.to_ascii_lowercase();
        let view_number = if matches!(
            phase.as_str(),
            "commit" | "commit_block" | "commit_envelope"
        ) {
            0
        } else {
            view_number
        };
        Self {
            network_id,
            block_height,
            view_number,
            phase,
        }
    }

    /// Derives the slot a request is bound to, when the request carries one.
    ///
    /// Only consensus-purpose requests with a
    /// [`CONSENSUS_ENCODING_PREFIX`]-tagged canonical payload are slot bound;
    /// everything else returns `None`.
    #[must_use]
    pub fn from_request(request: &RemoteSignRequest) -> Option<Self> {
        let SignPayload::Canonical { encoding, bytes } = &request.payload else {
            return None;
        };
        match request.purpose {
            SignPurpose::Consensus => {
                let phase = consensus_phase(encoding)?;
                if bytes.len() < CONSENSUS_POSITION_BYTES {
                    return None;
                }
                let block_height = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                let view_number = if matches!(
                    phase.as_str(),
                    "commit" | "commit_block" | "commit_envelope"
                ) {
                    0
                } else {
                    bytes[4]
                };
                Some(Self {
                    network_id: request.network,
                    block_height,
                    view_number,
                    phase,
                })
            }
            SignPurpose::StateRoot => {
                let mut parts = encoding.split('/');
                if parts.next()? != STATE_ROOT_ENCODING_PREFIX
                    || parts.next()? != "v1"
                    || parts.next().is_some()
                {
                    return None;
                }
                if bytes.len() < STATE_ROOT_POSITION_BYTES {
                    return None;
                }
                let root_index = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                Some(Self {
                    network_id: request.network,
                    block_height: root_index,
                    view_number: 0,
                    phase: "state-root".to_string(),
                })
            }
            _ => None,
        }
    }

    /// Human-readable form used in rejection messages and logs.
    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "network {} height {} view {} phase '{}'",
            self.network_id, self.block_height, self.view_number, self.phase
        )
    }
}

const CONSENSUS_ALLOWED_PHASES: &[&str] = &[
    "prepare_request",
    "prepare_response",
    "commit",
    "commit_block",
    "commit_envelope",
    "change_view",
    "recovery_request",
    "recovery_message",
];

/// Extracts the phase from an exact `neo-consensus/v1/<phase>` encoding.
pub(crate) fn consensus_phase(encoding: &str) -> Option<String> {
    let mut parts = encoding.split('/');
    let prefix = parts.next()?;
    let version = parts.next()?;
    let phase = parts.next()?;
    if parts.next().is_some()
        || prefix != CONSENSUS_ENCODING_PREFIX
        || version != "v1"
        || phase.trim() != phase
    {
        return None;
    }
    let normalized = phase.to_ascii_lowercase();
    CONSENSUS_ALLOWED_PHASES
        .contains(&normalized.as_str())
        .then_some(normalized)
}

/// Durable state of one dispatched signing request.
#[derive(Debug)]
pub enum JournalState {
    /// Recorded but not yet signed (deferred dispatch or a crash mid-signing).
    InFlight {
        /// Original signing request awaiting completion.
        request: RemoteSignRequest,
    },
    /// Durably completed; replayed verbatim on re-dispatch and query.
    Succeeded(RemoteSignResponse),
    /// Durably and permanently rejected; replayed verbatim.
    Failed(RemoteSignRejection),
}

/// One journaled request.
#[derive(Debug)]
pub struct JournalEntry {
    /// Digest binding the request content; re-use with another digest is an
    /// idempotency conflict.
    pub request_digest: [u8; 32],
    /// Authenticated caller common name that initiated the request.
    pub client_common_name: Option<String>,
    /// Signing key reference bound to this operation.
    pub key_ref: Option<KeyRef>,
    /// Signing purpose bound to this operation.
    pub purpose: Option<SignPurpose>,
    /// Durable state of the operation.
    pub state: JournalState,
}

/// One line of the append-only journal.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
enum JournalRecord {
    InFlight {
        request_id: String,
        request_digest: [u8; 32],
        request: RemoteSignRequest,
        #[serde(default)]
        slot: Option<ConsensusSlot>,
        #[serde(default)]
        client_common_name: Option<String>,
        #[serde(default)]
        key_ref: Option<KeyRef>,
        #[serde(default)]
        purpose: Option<SignPurpose>,
    },
    Succeeded {
        request_id: String,
        request_digest: [u8; 32],
        response: RemoteSignResponse,
        #[serde(default)]
        slot: Option<ConsensusSlot>,
        #[serde(default)]
        client_common_name: Option<String>,
        #[serde(default)]
        key_ref: Option<KeyRef>,
        #[serde(default)]
        purpose: Option<SignPurpose>,
    },
    Failed {
        request_id: String,
        request_digest: [u8; 32],
        rejection: RemoteSignRejection,
        #[serde(default)]
        slot: Option<ConsensusSlot>,
        #[serde(default)]
        client_common_name: Option<String>,
        #[serde(default)]
        key_ref: Option<KeyRef>,
        #[serde(default)]
        purpose: Option<SignPurpose>,
    },
}

/// Append-only, restart-surviving operation journal.
#[derive(Debug)]
pub struct Journal {
    journal: JsonlJournal,
    entries: BTreeMap<String, JournalEntry>,
    slots: BTreeMap<ConsensusSlot, String>,
    terminal_order: VecDeque<String>,
}

impl Journal {
    /// Opens (or creates) the journal inside `sealed_data_dir` and replays it.
    pub fn open(sealed_data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(sealed_data_dir).with_context(|| {
            format!(
                "failed to create the sealed-data directory {}",
                sealed_data_dir.display()
            )
        })?;
        let path = sealed_data_dir.join(JOURNAL_FILE_NAME);

        let mut entries = BTreeMap::new();
        let mut slots = BTreeMap::new();
        let mut terminal_order = VecDeque::new();
        let journal = JsonlJournal::open(&path, |record: JournalRecord| {
            apply_record(&mut entries, &mut slots, &mut terminal_order, record);
            Ok::<(), std::convert::Infallible>(())
        })
        .map_err(|error| match error {
            OpenError::Io(error) => anyhow::Error::new(error)
                .context(format!("failed to open the journal {}", path.display())),
            other => anyhow::Error::new(other),
        })?;
        match journal.repaired() {
            TailRepair::None => {}
            TailRepair::Terminated => {
                warn!(
                    "the last record of {} has no line terminator",
                    path.display()
                );
            }
            TailRepair::Truncated => {
                warn!(
                    "dropped an incomplete trailing record from {}",
                    path.display()
                );
            }
        }

        Ok(Self {
            journal,
            entries,
            slots,
            terminal_order,
        })
    }

    /// Location of the journal file.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.journal.path()
    }

    /// Number of journaled requests currently held in memory.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when nothing has been journaled yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Looks up one journaled request.
    #[must_use]
    pub fn get(&self, request_id: &str) -> Option<&JournalEntry> {
        self.entries.get(request_id)
    }

    /// Looks up one journaled request mutably.
    #[must_use]
    pub fn get_mut(&mut self, request_id: &str) -> Option<&mut JournalEntry> {
        self.entries.get_mut(request_id)
    }

    /// Request id that already occupies `slot`, if any.
    #[must_use]
    pub fn slot_owner(&self, slot: &ConsensusSlot) -> Option<&str> {
        self.slots.get(slot).map(String::as_str)
    }

    /// Durably records that the request is being processed. Must succeed
    /// before the sealed key is used.
    pub fn record_in_flight(
        &mut self,
        request: &RemoteSignRequest,
        slot: Option<&ConsensusSlot>,
        client_common_name: Option<&str>,
    ) -> Result<()> {
        if let Some(slot) = slot
            && let Some(owner) = self.slot_owner(slot)
            && owner != request.request_id
        {
            anyhow::bail!(
                "signing slot ({}) is already reserved by request '{owner}'",
                slot.describe()
            );
        }
        self.append(JournalRecord::InFlight {
            request_id: request.request_id.clone(),
            request_digest: request.request_digest,
            request: request.clone(),
            slot: slot.cloned(),
            client_common_name: client_common_name.map(str::to_string),
            key_ref: Some(request.key_ref.clone()),
            purpose: Some(request.purpose.clone()),
        })
    }

    /// Durably records a completed operation.
    pub fn record_succeeded(
        &mut self,
        request: &RemoteSignRequest,
        response: &RemoteSignResponse,
        slot: Option<&ConsensusSlot>,
        client_common_name: Option<&str>,
    ) -> Result<()> {
        self.append(JournalRecord::Succeeded {
            request_id: request.request_id.clone(),
            request_digest: request.request_digest,
            response: response.clone(),
            slot: slot.cloned(),
            client_common_name: client_common_name.map(str::to_string),
            key_ref: Some(request.key_ref.clone()),
            purpose: Some(request.purpose.clone()),
        })
    }

    /// Durably records a permanent rejection.
    pub fn record_failed(
        &mut self,
        request: &RemoteSignRequest,
        rejection: &RemoteSignRejection,
        slot: Option<&ConsensusSlot>,
        client_common_name: Option<&str>,
    ) -> Result<()> {
        self.append(JournalRecord::Failed {
            request_id: request.request_id.clone(),
            request_digest: request.request_digest,
            rejection: rejection.clone(),
            slot: slot.cloned(),
            client_common_name: client_common_name.map(str::to_string),
            key_ref: Some(request.key_ref.clone()),
            purpose: Some(request.purpose.clone()),
        })
    }

    /// Appends one record, forces it to stable storage, then applies it to the
    /// in-memory view. A failed append leaves memory untouched, so the caller
    /// answers ambiguously instead of diverging from the disk.
    fn append(&mut self, record: JournalRecord) -> Result<()> {
        self.journal.append(&record).with_context(|| {
            format!(
                "failed to append to the journal {} (durability is required for anti-double-sign)",
                self.journal.path().display()
            )
        })?;
        apply_record(
            &mut self.entries,
            &mut self.slots,
            &mut self.terminal_order,
            record,
        );
        Ok(())
    }
}

/// Applies one record to the in-memory view. The first request to claim a
/// slot keeps it; completion records never release it, because a slot must
/// stay reserved for the whole consensus round (and beyond, across restarts).
fn apply_record(
    entries: &mut BTreeMap<String, JournalEntry>,
    slots: &mut BTreeMap<ConsensusSlot, String>,
    terminal_order: &mut VecDeque<String>,
    record: JournalRecord,
) {
    match record {
        JournalRecord::InFlight {
            request_id,
            request_digest,
            request,
            slot,
            client_common_name,
            key_ref,
            purpose,
        } => {
            reserve(slots, slot, &request_id);
            // A completed entry is never downgraded by a late in-flight record.
            let completed = matches!(
                entries.get(&request_id).map(|entry| &entry.state),
                Some(JournalState::Succeeded(_) | JournalState::Failed(_))
            );
            if !completed {
                entries.insert(
                    request_id,
                    JournalEntry {
                        request_digest,
                        client_common_name,
                        key_ref: key_ref.or_else(|| Some(request.key_ref.clone())),
                        purpose: purpose.or_else(|| Some(request.purpose.clone())),
                        state: JournalState::InFlight { request },
                    },
                );
            }
        }
        JournalRecord::Succeeded {
            request_id,
            request_digest,
            response,
            slot,
            client_common_name,
            key_ref,
            purpose,
        } => {
            reserve(slots, slot, &request_id);
            let existing = entries.get(&request_id);
            let client_common_name =
                client_common_name.or_else(|| existing.and_then(|e| e.client_common_name.clone()));
            let key_ref = key_ref
                .or_else(|| Some(response.key_ref.clone()))
                .or_else(|| existing.and_then(|e| e.key_ref.clone()));
            let purpose = purpose.or_else(|| existing.and_then(|e| e.purpose.clone()));
            entries.insert(
                request_id.clone(),
                JournalEntry {
                    request_digest,
                    client_common_name,
                    key_ref,
                    purpose,
                    state: JournalState::Succeeded(response),
                },
            );
            terminal_order.push_back(request_id);
            prune_terminal_entries(entries, terminal_order);
        }
        JournalRecord::Failed {
            request_id,
            request_digest,
            rejection,
            slot,
            client_common_name,
            key_ref,
            purpose,
        } => {
            reserve(slots, slot, &request_id);
            let existing = entries.get(&request_id);
            let client_common_name =
                client_common_name.or_else(|| existing.and_then(|e| e.client_common_name.clone()));
            let key_ref = key_ref
                .or_else(|| Some(rejection.key_ref.clone()))
                .or_else(|| existing.and_then(|e| e.key_ref.clone()));
            let purpose = purpose.or_else(|| existing.and_then(|e| e.purpose.clone()));
            entries.insert(
                request_id.clone(),
                JournalEntry {
                    request_digest,
                    client_common_name,
                    key_ref,
                    purpose,
                    state: JournalState::Failed(rejection),
                },
            );
            terminal_order.push_back(request_id);
            prune_terminal_entries(entries, terminal_order);
        }
    }
}

fn prune_terminal_entries(
    entries: &mut BTreeMap<String, JournalEntry>,
    terminal_order: &mut VecDeque<String>,
) {
    while entries.len() > MAX_IN_MEMORY_JOURNAL_ENTRIES {
        let Some(oldest) = terminal_order.pop_front() else {
            break;
        };
        if matches!(
            entries.get(&oldest).map(|entry| &entry.state),
            Some(JournalState::Succeeded(_) | JournalState::Failed(_))
        ) {
            entries.remove(&oldest);
        }
    }
}

fn reserve(
    slots: &mut BTreeMap<ConsensusSlot, String>,
    slot: Option<ConsensusSlot>,
    request_id: &str,
) {
    if let Some(slot) = slot {
        slots.entry(slot).or_insert_with(|| request_id.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signing::{DigestAlgorithm, KeyRef, REMOTE_SIGNER_PROTOCOL_VERSION};

    #[test]
    fn consensus_slots_are_derived_from_the_canonical_position() {
        let request = slot_request(
            "req-slot",
            "neo-consensus/v1/commit",
            &[0, 0, 0, 7, 3, 0xAA],
        );
        let slot = ConsensusSlot::from_request(&request).expect("slot");
        assert_eq!(slot.network_id, 860_833_102);
        assert_eq!(slot.block_height, 7);
        // `commit` slots are height-only (view pinned to 0) to prevent cross-view equivocation.
        assert_eq!(slot.view_number, 0);
        assert_eq!(slot.phase, "commit");
        assert_eq!(
            slot.describe(),
            "network 860833102 height 7 view 0 phase 'commit'"
        );

        let prep_req = slot_request(
            "req-prep",
            "neo-consensus/v1/prepare_request",
            &[0, 0, 0, 7, 3, 0xAA],
        );
        let prep_slot = ConsensusSlot::from_request(&prep_req).expect("prep slot");
        assert_eq!(prep_slot.block_height, 7);
        assert_eq!(prep_slot.view_number, 3);
        assert_eq!(prep_slot.phase, "prepare_request");

        let mut sr_req = slot_request("req-sr", "neo-state-root/v1", &[0, 0, 0, 42, 0xBB]);
        sr_req.purpose = SignPurpose::StateRoot;
        let sr_slot = ConsensusSlot::from_request(&sr_req).expect("state-root slot");
        assert_eq!(sr_slot.block_height, 42);
        assert_eq!(sr_slot.view_number, 0);
        assert_eq!(sr_slot.phase, "state-root");

        let mut sr_bad = slot_request("req-sr-bad", "neo-state-root/v2", &[0, 0, 0, 42]);
        sr_bad.purpose = SignPurpose::StateRoot;
        assert!(ConsensusSlot::from_request(&sr_bad).is_none());
        let mut sr_short = slot_request("req-sr-short", "neo-state-root/v1", &[0, 0, 42]);
        sr_short.purpose = SignPurpose::StateRoot;
        assert!(ConsensusSlot::from_request(&sr_short).is_none());
    }

    #[test]
    fn digest_payloads_are_not_slot_bound() {
        let mut request = slot_request("req-digest", "neo-consensus/v1/commit", &[0, 0, 0, 7, 3]);
        request.payload = SignPayload::Digest {
            algorithm: DigestAlgorithm::Sha256,
            digest: [3; 32],
        };
        assert!(ConsensusSlot::from_request(&request).is_none());
    }

    #[test]
    fn short_or_foreign_payloads_are_not_slot_bound() {
        assert!(
            ConsensusSlot::from_request(&slot_request(
                "req-short",
                "neo-consensus/v1/commit",
                &[1, 2]
            ))
            .is_none()
        );
        assert!(
            ConsensusSlot::from_request(&slot_request(
                "req-foreign",
                "neo-batch/v1",
                &[0, 0, 0, 7, 3]
            ))
            .is_none()
        );
        assert!(
            ConsensusSlot::from_request(&slot_request(
                "req-bad-version",
                "neo-consensus/v2/commit",
                &[0, 0, 0, 7, 3]
            ))
            .is_none()
        );
        assert!(
            ConsensusSlot::from_request(&slot_request(
                "req-extra-slash",
                "neo-consensus/v1/extra/commit",
                &[0, 0, 0, 7, 3]
            ))
            .is_none()
        );
        assert!(
            ConsensusSlot::from_request(&slot_request(
                "req-unknown-phase",
                "neo-consensus/v1/commit2",
                &[0, 0, 0, 7, 3]
            ))
            .is_none()
        );
    }

    #[test]
    fn journal_replays_after_reopen_and_keeps_the_slot_reserved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let slot = ConsensusSlot::new(860_833_102, 12, 1, "commit");
        let request = slot_request("req-durable", "neo-consensus/v1/commit", &[0, 0, 0, 12, 1]);
        {
            let mut journal = Journal::open(dir.path()).expect("journal");
            journal
                .record_in_flight(&request, Some(&slot), None)
                .expect("in-flight record");
            journal
                .record_failed(&request, &rejection(&request), None, None)
                .expect("failed record");
            assert_eq!(journal.slot_owner(&slot), Some("req-durable"));
        }
        let journal = Journal::open(dir.path()).expect("reopened journal");
        assert_eq!(journal.len(), 1);
        assert_eq!(journal.slot_owner(&slot), Some("req-durable"));
        assert!(matches!(
            journal.get("req-durable").map(|entry| &entry.state),
            Some(JournalState::Failed(_))
        ));
    }

    #[test]
    fn a_torn_trailing_record_is_truncated_on_reopen() {
        let dir = tempfile::tempdir().expect("tempdir");
        let request = slot_request("req-torn", "neo-consensus/v1/commit", &[0, 0, 0, 3, 0]);
        {
            let mut journal = Journal::open(dir.path()).expect("journal");
            journal
                .record_in_flight(&request, None, None)
                .expect("record");
        }
        let path = dir.path().join(JOURNAL_FILE_NAME);
        let mut text = std::fs::read_to_string(&path).expect("read journal");
        text.push_str("{\"record\":\"succeeded\",\"request_id\":\"trunc");
        std::fs::write(&path, text).expect("write torn journal");

        let mut journal = Journal::open(dir.path()).expect("reopened journal");
        assert_eq!(journal.len(), 1);
        // The truncated file is appendable again.
        journal
            .record_in_flight(&request, None, None)
            .expect("append");
        assert_eq!(
            std::fs::read_to_string(&path)
                .expect("read journal")
                .lines()
                .count(),
            2
        );
    }

    #[test]
    fn truncation_stops_at_the_last_complete_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let slot = ConsensusSlot::new(860_833_102, 4, 0, "commit");
        let first = slot_request("req-first", "neo-consensus/v1/commit", &[0, 0, 0, 4, 0]);
        let second = slot_request("req-second", "neo-consensus/v1/commit", &[0, 0, 0, 5, 0]);
        {
            let mut journal = Journal::open(dir.path()).expect("journal");
            journal
                .record_in_flight(&first, Some(&slot), None)
                .expect("first record");
            journal
                .record_in_flight(&second, None, None)
                .expect("second record");
        }
        let path = dir.path().join(JOURNAL_FILE_NAME);
        let intact = std::fs::read(&path).expect("read journal");
        let mut torn = intact.clone();
        torn.extend_from_slice(b"{\"record\":\"in_flight\",\"request_id\":\"req-th");
        std::fs::write(&path, torn).expect("write torn journal");

        let journal = Journal::open(dir.path()).expect("reopened journal");
        assert_eq!(journal.len(), 2);
        assert_eq!(journal.slot_owner(&slot), Some("req-first"));
        // Only the torn bytes are gone; both complete records are untouched.
        assert_eq!(std::fs::read(&path).expect("read journal"), intact);
    }

    #[test]
    fn a_complete_record_without_its_terminator_survives_later_appends() {
        let dir = tempfile::tempdir().expect("tempdir");
        let slot = ConsensusSlot::new(860_833_102, 9, 2, "commit");
        let first = slot_request("req-first", "neo-consensus/v1/commit", &[0, 0, 0, 9, 2]);
        let second = slot_request("req-second", "neo-consensus/v1/commit", &[0, 0, 0, 10, 0]);
        {
            let mut journal = Journal::open(dir.path()).expect("journal");
            journal
                .record_in_flight(&first, Some(&slot), None)
                .expect("first record");
        }
        let path = dir.path().join(JOURNAL_FILE_NAME);
        let intact = std::fs::read(&path).expect("read journal");
        assert_eq!(intact.last(), Some(&b'\n'));
        std::fs::write(&path, &intact[..intact.len() - 1]).expect("drop the terminator");

        {
            let mut journal = Journal::open(dir.path()).expect("reopened journal");
            assert_eq!(journal.len(), 1);
            assert_eq!(journal.slot_owner(&slot), Some("req-first"));
            assert_eq!(std::fs::read(&path).expect("read journal"), intact);
            journal
                .record_in_flight(&second, None, None)
                .expect("append");
        }

        // The append did not fuse with the unterminated record, so neither is
        // mistaken for a torn tail on the next boot.
        let journal = Journal::open(dir.path()).expect("journal after the append");
        assert_eq!(journal.len(), 2);
        assert_eq!(journal.slot_owner(&slot), Some("req-first"));
        assert!(journal.get("req-second").is_some());
    }

    #[test]
    fn a_corrupted_record_before_the_tail_fails_closed_and_keeps_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let request = slot_request("req-kept", "neo-consensus/v1/commit", &[0, 0, 0, 6, 0]);
        {
            let mut journal = Journal::open(dir.path()).expect("journal");
            journal
                .record_in_flight(&request, None, None)
                .expect("record");
        }
        let path = dir.path().join(JOURNAL_FILE_NAME);
        let record = std::fs::read(&path).expect("read journal");
        let mut corrupted = b"{\"record\":\"succeeded\",\"request_id\":\"trunc\n".to_vec();
        corrupted.extend_from_slice(&record);
        std::fs::write(&path, &corrupted).expect("write corrupted journal");

        let error = Journal::open(dir.path()).expect_err("a corrupted journal must not open");
        assert!(error.to_string().contains("corrupted at byte 0"), "{error}");
        assert_eq!(std::fs::read(&path).expect("read journal"), corrupted);
    }

    fn slot_request(request_id: &str, encoding: &str, bytes: &[u8]) -> RemoteSignRequest {
        RemoteSignRequest {
            schema_version: REMOTE_SIGNER_PROTOCOL_VERSION,
            request_id: request_id.to_string(),
            key_ref: KeyRef::new("remote", "validator-1", 2),
            network: 860_833_102,
            purpose: SignPurpose::Consensus,
            payload: SignPayload::Canonical {
                encoding: encoding.to_string(),
                bytes: bytes.to_vec(),
            },
            request_digest: [5; 32],
            policy_version: "policy-v1".to_string(),
            attestation_session_id: None,
        }
    }

    fn rejection(request: &RemoteSignRequest) -> RemoteSignRejection {
        RemoteSignRejection {
            schema_version: REMOTE_SIGNER_PROTOCOL_VERSION,
            request_id: request.request_id.clone(),
            key_ref: request.key_ref.clone(),
            request_digest: request.request_digest,
            policy_version: request.policy_version.clone(),
            service_identity: "signer.prod".to_string(),
            code: "policy_permanent_denial".to_string(),
            message: "test".to_string(),
            permanent: true,
            attestation_session_id: None,
            session_signature: None,
        }
    }
}
