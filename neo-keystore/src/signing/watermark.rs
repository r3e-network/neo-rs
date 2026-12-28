//! Shared physical double-sign high-watermark protection ledger.
//!
//! Covers **both** dBFT consensus messages `(network_id, block_height, view_number, phase)`
//! and `StateRoot` signatures `(network_id, root_index)` in one durable `fsync`
//! append-only JSONL file backed by [`neo_primitives::durable_fs::JsonlJournal`].
//!
//! Designed to be shared identically across local `neo-node` wallets, HSM/TEE
//! providers, and remote `neo-signer-server` enclaves so a restart, failover,
//! or misconfigured duplicate validator can never sign two conflicting payloads
//! for the same consensus slot or state-root height.

use std::collections::BTreeMap;
use std::path::Path;

use neo_primitives::durable_fs::{JournalLease, JsonlJournal, OpenError};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// One uniquely signable position protected against equivocation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WatermarkSlot {
    /// dBFT 2.0 consensus message slot.
    Consensus {
        /// Neo network magic.
        network_id: u32,
        /// Block height.
        block_height: u32,
        /// Consensus view number within the height.
        view_number: u8,
        /// Canonical phase (`prepare_request`, `prepare_response`, `commit`, `change_view`, etc.).
        phase: String,
    },
    /// StateService signed `StateRoot` slot.
    StateRoot {
        /// Neo network magic.
        network_id: u32,
        /// Block index the state root commits to.
        root_index: u32,
    },
    /// StateService `Vote` (`0x00`) slot (shares the `state_root_floor` domain,
    /// distinct from `StateRoot` so a validator can sign both a vote and a root
    /// at the same index without colliding with `consensus_floor`).
    StateRootVote {
        /// Neo network magic.
        network_id: u32,
        /// Block index the state-root vote covers.
        root_index: u32,
    },
    /// StateService envelope carrying a threshold-signed root (message 0x01).
    /// The envelope, vote and inner root each have different signed bytes.
    StateRootAnnouncement {
        /// Neo network magic.
        network_id: u32,
        /// Index of the enclosed root.
        root_index: u32,
    },
}

impl WatermarkSlot {
    /// Creates a normalized lowercase consensus slot.
    ///
    /// In dBFT 2.0, committing two different blocks at the same height across
    /// distinct views is equivocation (safety violation), so `commit` /
    /// `dbft-commit` / `block` slots are height-only (`view_number = 0`).
    /// Legacy `commit_block` / `commit_envelope` labels are canonicalized to
    /// `block` / `dbft-commit` so all transports share the same slots.
    #[must_use]
    pub fn consensus(network_id: u32, block_height: u32, view_number: u8, phase: &str) -> Self {
        let lower = phase.to_ascii_lowercase();
        let phase = match lower.as_str() {
            "commit_block" => "block".to_string(),
            "commit_envelope" => "dbft-commit".to_string(),
            _ => lower,
        };
        let view_number = if matches!(phase.as_str(), "commit" | "dbft-commit" | "block") {
            0
        } else {
            view_number
        };
        Self::Consensus {
            network_id,
            block_height,
            view_number,
            phase,
        }
    }

    fn normalized(self) -> Self {
        match self {
            Self::Consensus {
                network_id,
                block_height,
                view_number,
                phase,
            } => Self::consensus(network_id, block_height, view_number, &phase),
            other => other,
        }
    }

    /// Creates a `StateRoot` slot.
    #[must_use]
    pub const fn state_root(network_id: u32, root_index: u32) -> Self {
        Self::StateRoot {
            network_id,
            root_index,
        }
    }

    /// Creates a `StateService` `Vote` slot under the `state_root_floor` domain.
    #[must_use]
    pub const fn state_root_vote(network_id: u32, root_index: u32) -> Self {
        Self::StateRootVote {
            network_id,
            root_index,
        }
    }

    /// An authenticated state-root announcement at the given height.
    #[must_use]
    pub const fn state_root_announcement(network_id: u32, root_index: u32) -> Self {
        Self::StateRootAnnouncement {
            network_id,
            root_index,
        }
    }

    /// Returns a human-readable slot label for rejection messages and alerts.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Consensus {
                network_id,
                block_height,
                view_number,
                phase,
            } => format!(
                "consensus(network={network_id}, height={block_height}, view={view_number}, phase={phase})"
            ),
            Self::StateRoot {
                network_id,
                root_index,
            } => format!("state_root(network={network_id}, index={root_index})"),
            Self::StateRootVote {
                network_id,
                root_index,
            } => format!("state_root_vote(network={network_id}, index={root_index})"),
            Self::StateRootAnnouncement {
                network_id,
                root_index,
            } => format!("state_root_announcement(network={network_id}, index={root_index})"),
        }
    }
}

/// Rejection returned when a signing request violates double-sign invariants.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DoubleSignError {
    /// A conflicting payload digest was already signed (or attempted) for this slot.
    #[error(
        "double-sign refused for {slot}: existing digest {existing_hex}, attempted {attempted_hex}"
    )]
    Equivocation {
        /// Human-readable slot description.
        slot: String,
        /// Hex-encoded digest already bound to the slot.
        existing_hex: String,
        /// Hex-encoded conflicting digest rejected.
        attempted_hex: String,
    },
    /// Signing at or below a quorum-anchored consensus height was refused
    /// (defends against whole-directory snapshot rollback double-signing).
    #[error(
        "double-sign refused for network {network_id}: height {attempted_height} <= quorum-anchored floor {anchored_floor}"
    )]
    BelowAnchoredFloor {
        /// Neo network magic.
        network_id: u32,
        /// Height attempted by the signing request.
        attempted_height: u32,
        /// Monotonic height anchored via verified `M = 2f + 1` committee quorum.
        anchored_floor: u32,
    },
    /// Quorum-anchor verification rejected the header proof.
    #[error("quorum state anchor failed: {0}")]
    InvalidQuorumAnchor(String),
    /// Durable watermark journal could not be opened or synced safely.
    #[error("double-sign watermark journal error: {0}")]
    Journal(String),
}

/// Default number of most-recent heights retained per network before older slots
/// collapse into a monotonic floor (`consensus_floor` / `state_root_floor`).
pub const DEFAULT_SLOT_WINDOW: u32 = 1024;

/// Number of appended journal records after which [`DoubleSignGuard`] compacts
/// the log atomically into a bounded snapshot.
pub const DEFAULT_COMPACT_THRESHOLD: usize = 4096;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WatermarkRecord {
    slot: WatermarkSlot,
    digest: [u8; 32],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FloorRecord {
    floor_network: u32,
    consensus_floor: Option<u32>,
    state_root_floor: Option<u32>,
    highest_consensus_height: Option<u32>,
    highest_state_root_index: Option<u32>,
}

/// Backward-compatible JSONL line format: existing logs contain bare
/// [`WatermarkRecord`] objects; compacted snapshots and floor anchors append
/// [`FloorRecord`] objects.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum JournalLine {
    Floor(FloorRecord),
    Slot(WatermarkRecord),
}

#[derive(Debug)]
struct GuardState {
    slots: BTreeMap<WatermarkSlot, [u8; 32]>,
    highest_consensus_height: BTreeMap<u32, u32>,
    highest_state_root_index: BTreeMap<u32, u32>,
    /// Monotonic floor defending against full-directory rollback and bounding slot memory.
    consensus_floor: BTreeMap<u32, u32>,
    /// Monotonic floor for `StateRoot` indices so pruned heights remain permanently blocked.
    state_root_floor: BTreeMap<u32, u32>,
    slot_window: u32,
    appended_since_compact: usize,
}

impl Default for GuardState {
    fn default() -> Self {
        Self::with_window(DEFAULT_SLOT_WINDOW)
    }
}

/// Returns `true` when `height` must be rejected under `anchored_floor`.
#[inline]
const fn is_height_blocked_by_floor(height: u32, anchored_floor: u32) -> bool {
    height <= anchored_floor
}

/// Computes the monotonic floor produced by retaining `window` heights below
/// `highest` without ever regressing below `current_floor`.
#[inline]
const fn advance_floor_for_window(current_floor: u32, highest: u32, window: u32) -> u32 {
    if highest > window {
        let target_floor = highest.saturating_sub(window);
        if target_floor > current_floor {
            target_floor
        } else {
            current_floor
        }
    } else {
        current_floor
    }
}

impl GuardState {
    fn with_window(slot_window: u32) -> Self {
        Self {
            slots: BTreeMap::new(),
            highest_consensus_height: BTreeMap::new(),
            highest_state_root_index: BTreeMap::new(),
            consensus_floor: BTreeMap::new(),
            state_root_floor: BTreeMap::new(),
            slot_window,
            appended_since_compact: 0,
        }
    }

    fn check_floor(&self, slot: &WatermarkSlot) -> Result<(), DoubleSignError> {
        match slot {
            WatermarkSlot::Consensus {
                network_id,
                block_height,
                ..
            } => {
                if let Some(&floor) = self.consensus_floor.get(network_id)
                    && is_height_blocked_by_floor(*block_height, floor)
                {
                    return Err(DoubleSignError::BelowAnchoredFloor {
                        network_id: *network_id,
                        attempted_height: *block_height,
                        anchored_floor: floor,
                    });
                }
            }
            WatermarkSlot::StateRoot {
                network_id,
                root_index,
            }
            | WatermarkSlot::StateRootAnnouncement {
                network_id,
                root_index,
            }
            | WatermarkSlot::StateRootVote {
                network_id,
                root_index,
            } => {
                if let Some(&floor) = self.state_root_floor.get(network_id)
                    && is_height_blocked_by_floor(*root_index, floor)
                {
                    return Err(DoubleSignError::BelowAnchoredFloor {
                        network_id: *network_id,
                        attempted_height: *root_index,
                        anchored_floor: floor,
                    });
                }
            }
        }
        Ok(())
    }

    fn prune_network(&mut self, network_id: u32) {
        if let Some(&highest) = self.highest_consensus_height.get(&network_id)
            && highest > self.slot_window
        {
            let floor_entry = self.consensus_floor.entry(network_id).or_insert(0);
            *floor_entry = advance_floor_for_window(*floor_entry, highest, self.slot_window);
            let effective_floor = *floor_entry;
            self.slots.retain(|slot, _| match slot {
                WatermarkSlot::Consensus {
                    network_id: net,
                    block_height,
                    ..
                } if *net == network_id => *block_height > effective_floor,
                _ => true,
            });
        }
        if let Some(&highest) = self.highest_state_root_index.get(&network_id)
            && highest > self.slot_window
        {
            let floor_entry = self.state_root_floor.entry(network_id).or_insert(0);
            *floor_entry = advance_floor_for_window(*floor_entry, highest, self.slot_window);
            let effective_floor = *floor_entry;
            self.slots.retain(|slot, _| match slot {
                WatermarkSlot::StateRoot {
                    network_id: net,
                    root_index,
                }
                | WatermarkSlot::StateRootAnnouncement {
                    network_id: net,
                    root_index,
                }
                | WatermarkSlot::StateRootVote {
                    network_id: net,
                    root_index,
                } if *net == network_id => *root_index > effective_floor,
                _ => true,
            });
        }
    }

    fn apply_floor(&mut self, rec: FloorRecord) {
        let net = rec.floor_network;
        if let Some(f) = rec.consensus_floor {
            self.consensus_floor
                .entry(net)
                .and_modify(|h| *h = (*h).max(f))
                .or_insert(f);
        }
        if let Some(f) = rec.state_root_floor {
            self.state_root_floor
                .entry(net)
                .and_modify(|h| *h = (*h).max(f))
                .or_insert(f);
        }
        if let Some(h) = rec.highest_consensus_height {
            self.highest_consensus_height
                .entry(net)
                .and_modify(|cur| *cur = (*cur).max(h))
                .or_insert(h);
        }
        if let Some(h) = rec.highest_state_root_index {
            self.highest_state_root_index
                .entry(net)
                .and_modify(|cur| *cur = (*cur).max(h))
                .or_insert(h);
        }
        self.prune_network(net);
    }

    fn apply_line(&mut self, line: JournalLine) -> Result<(), DoubleSignError> {
        match line {
            JournalLine::Floor(floor) => {
                self.apply_floor(floor);
                Ok(())
            }
            JournalLine::Slot(record) => self.apply(record),
        }
    }

    fn check_conflicts(
        &self,
        slot: &WatermarkSlot,
        digest: &[u8; 32],
    ) -> Result<(), DoubleSignError> {
        if let Some(&existing) = self.slots.get(slot)
            && !neo_cryptography::ct_hash_eq(&existing, digest)
        {
            return Err(DoubleSignError::Equivocation {
                slot: slot.describe(),
                existing_hex: to_hex(&existing),
                attempted_hex: to_hex(digest),
            });
        }
        if let WatermarkSlot::Consensus {
            network_id,
            block_height,
            view_number: 0,
            phase,
        } = slot
        {
            let aliases: &[&str] = match phase.as_str() {
                "commit" => &["block", "dbft-commit"],
                "block" | "dbft-commit" => &["commit"],
                _ => &[],
            };
            for &alias in aliases {
                let alias_slot = WatermarkSlot::Consensus {
                    network_id: *network_id,
                    block_height: *block_height,
                    view_number: 0,
                    phase: alias.to_string(),
                };
                if let Some(&existing) = self.slots.get(&alias_slot)
                    && !neo_cryptography::ct_hash_eq(&existing, digest)
                {
                    return Err(DoubleSignError::Equivocation {
                        slot: format!(
                            "{} (conflicts with {})",
                            slot.describe(),
                            alias_slot.describe()
                        ),
                        existing_hex: to_hex(&existing),
                        attempted_hex: to_hex(digest),
                    });
                }
            }
        }
        Ok(())
    }

    fn apply(&mut self, mut record: WatermarkRecord) -> Result<(), DoubleSignError> {
        record.slot = record.slot.normalized();
        self.check_conflicts(&record.slot, &record.digest)?;
        let net = match &record.slot {
            WatermarkSlot::Consensus {
                network_id,
                block_height,
                ..
            } => {
                self.highest_consensus_height
                    .entry(*network_id)
                    .and_modify(|h| *h = (*h).max(*block_height))
                    .or_insert(*block_height);
                *network_id
            }
            WatermarkSlot::StateRoot {
                network_id,
                root_index,
            }
            | WatermarkSlot::StateRootAnnouncement {
                network_id,
                root_index,
            }
            | WatermarkSlot::StateRootVote {
                network_id,
                root_index,
            } => {
                self.highest_state_root_index
                    .entry(*network_id)
                    .and_modify(|h| *h = (*h).max(*root_index))
                    .or_insert(*root_index);
                *network_id
            }
        };
        self.slots.insert(record.slot, record.digest);
        self.prune_network(net);
        Ok(())
    }

    fn snapshot_lines(&self) -> Vec<JournalLine> {
        let mut nets = std::collections::BTreeSet::new();
        nets.extend(self.consensus_floor.keys().copied());
        nets.extend(self.state_root_floor.keys().copied());
        nets.extend(self.highest_consensus_height.keys().copied());
        nets.extend(self.highest_state_root_index.keys().copied());
        let mut out = Vec::with_capacity(nets.len() + self.slots.len());
        for net in nets {
            out.push(JournalLine::Floor(FloorRecord {
                floor_network: net,
                consensus_floor: self.consensus_floor.get(&net).copied(),
                state_root_floor: self.state_root_floor.get(&net).copied(),
                highest_consensus_height: self.highest_consensus_height.get(&net).copied(),
                highest_state_root_index: self.highest_state_root_index.get(&net).copied(),
            }));
        }
        for (slot, &digest) in &self.slots {
            out.push(JournalLine::Slot(WatermarkRecord {
                slot: slot.clone(),
                digest,
            }));
        }
        out
    }
}

/// Durable fail-closed double-sign guard shared across local and remote signers.
pub struct DoubleSignGuard {
    inner: Mutex<(JsonlJournal, GuardState)>,
    // Drop the open journal before releasing the lease on its stable sibling.
    _lease: JournalLease,
}

impl std::fmt::Debug for DoubleSignGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.inner.lock();
        f.debug_struct("DoubleSignGuard")
            .field("tracked_slots", &guard.1.slots.len())
            .finish_non_exhaustive()
    }
}

impl DoubleSignGuard {
    /// Opens (or creates) the durable `fsync` watermark ledger at `path`.
    ///
    /// Repairs a torn trailing record caused by a crash mid-write; fails closed
    /// on corruption anywhere else in the log.
    pub fn open(path: &Path) -> Result<Self, DoubleSignError> {
        Self::open_with_window(path, DEFAULT_SLOT_WINDOW)
    }

    /// Opens (or creates) the durable watermark ledger with an explicit
    /// sliding-window retention height count per network.
    pub fn open_with_window(path: &Path, slot_window: u32) -> Result<Self, DoubleSignError> {
        let mut lease = JournalLease::acquire(path).map_err(|e| {
            DoubleSignError::Journal(format!("cannot exclusively lock {}: {e}", path.display()))
        })?;
        let mut state = GuardState::with_window(slot_window);
        let journal = JsonlJournal::open(path, |line: JournalLine| state.apply_line(line))
            .map_err(|e| match e {
                OpenError::Replay(err) => err,
                other => DoubleSignError::Journal(format!("open {}: {other}", path.display())),
            })?;
        lease.mark_initialized().map_err(|e| {
            DoubleSignError::Journal(format!("cannot record lease for {}: {e}", path.display()))
        })?;
        Ok(Self {
            inner: Mutex::new((journal, state)),
            _lease: lease,
        })
    }

    fn compact_locked(
        journal: &mut JsonlJournal,
        state: &mut GuardState,
    ) -> Result<usize, DoubleSignError> {
        let lines = state.snapshot_lines();
        let mut buf = Vec::with_capacity(lines.len() * 128);
        for line in &lines {
            serde_json::to_writer(&mut buf, line)
                .map_err(|e| DoubleSignError::Journal(format!("encode snapshot: {e}")))?;
            buf.push(b'\n');
        }
        let target_path = journal.path().to_path_buf();
        let mut tmp_os = target_path.as_os_str().to_os_string();
        tmp_os.push(".compact.tmp");
        let tmp_path = std::path::PathBuf::from(tmp_os);
        {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp_path)
                .map_err(|e| DoubleSignError::Journal(format!("create compact tmp: {e}")))?;
            file.write_all(&buf)
                .map_err(|e| DoubleSignError::Journal(format!("write compact tmp: {e}")))?;
            file.sync_all()
                .map_err(|e| DoubleSignError::Journal(format!("sync compact tmp: {e}")))?;
        }
        journal.close();
        let swap_res = neo_primitives::durable_fs::replace_file_durable(&tmp_path, &target_path);
        let reopen_res = journal.reopen();
        if let Err(e) = swap_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(DoubleSignError::Journal(format!("compact swap: {e}")));
        }
        reopen_res.map_err(|e| DoubleSignError::Journal(format!("compact reopen: {e}")))?;
        state.appended_since_compact = 0;
        Ok(lines.len())
    }

    /// Atomically compacts the durable JSONL watermark file down to the current
    /// monotonic floors, highest heights, and in-window slots.
    pub fn compact(&self) -> Result<usize, DoubleSignError> {
        let mut guard = self.inner.lock();
        let (journal, state) = &mut *guard;
        Self::compact_locked(journal, state)
    }

    /// Returns the number of live slot bindings currently retained in memory.
    #[must_use]
    pub fn tracked_slots(&self) -> usize {
        self.inner.lock().1.slots.len()
    }

    /// Atomically checks `slot` against `digest` and persists the binding via
    /// `fsync` **before** returning `Ok(())`.
    ///
    /// Re-signing the exact same `(slot, digest)` is idempotent (`Ok(())`);
    /// signing any different digest for an already-bound `slot` returns
    /// [`DoubleSignError::Equivocation`] without mutating the ledger.
    pub fn check_and_record(
        &self,
        slot: WatermarkSlot,
        digest: [u8; 32],
    ) -> Result<(), DoubleSignError> {
        let slot = slot.normalized();
        let mut guard = self.inner.lock();
        let (journal, state) = &mut *guard;
        state.check_floor(&slot)?;
        state.check_conflicts(&slot, &digest)?;
        if state.slots.contains_key(&slot) {
            return Ok(());
        }
        let record = WatermarkRecord {
            slot: slot.clone(),
            digest,
        };
        journal
            .append(&JournalLine::Slot(record.clone()))
            .map_err(|e| DoubleSignError::Journal(e.to_string()))?;
        state.apply(record)?;
        state.appended_since_compact = state.appended_since_compact.saturating_add(1);
        if state.appended_since_compact >= DEFAULT_COMPACT_THRESHOLD {
            Self::compact_locked(journal, state)?;
        }
        Ok(())
    }

    /// Returns the highest consensus height recorded for `network_id`, if any.
    #[must_use]
    pub fn highest_consensus_height(&self, network_id: u32) -> Option<u32> {
        self.inner
            .lock()
            .1
            .highest_consensus_height
            .get(&network_id)
            .copied()
    }

    /// Returns the highest `StateRoot` index recorded for `network_id`, if any.
    #[must_use]
    pub fn highest_state_root_index(&self, network_id: u32) -> Option<u32> {
        self.inner
            .lock()
            .1
            .highest_state_root_index
            .get(&network_id)
            .copied()
    }

    /// Monotonically raises the quorum-anchored consensus floor for `network_id`.
    ///
    /// Never regresses below an already-anchored floor. Once set, consensus
    /// signing requests at or below `anchored_height` fail closed with
    /// [`DoubleSignError::BelowAnchoredFloor`].
    pub fn advance_consensus_floor(
        &self,
        network_id: u32,
        anchored_height: u32,
    ) -> Result<(), DoubleSignError> {
        let mut guard = self.inner.lock();
        let (journal, state) = &mut *guard;
        let rec = FloorRecord {
            floor_network: network_id,
            consensus_floor: Some(anchored_height),
            state_root_floor: None,
            highest_consensus_height: None,
            highest_state_root_index: None,
        };
        journal
            .append(&JournalLine::Floor(rec.clone()))
            .map_err(|err| DoubleSignError::Journal(err.to_string()))?;
        state.apply_floor(rec);
        Ok(())
    }

    /// Returns the currently active quorum-anchored consensus floor for `network_id`.
    #[must_use]
    pub fn consensus_floor(&self, network_id: u32) -> Option<u32> {
        self.inner
            .lock()
            .1
            .consensus_floor
            .get(&network_id)
            .copied()
    }
}

/// Verifies an `M = n - (n - 1) / 3` Neo dBFT committee quorum over
/// `header_sign_data` and advances `guard`'s monotonic consensus floor to
/// `header_index`.
///
/// Defends TEE validators against whole-directory snapshot rollback attacks:
/// even if the host restores a stale/empty watermark file, cold-start signing
/// cannot emit consensus votes at or below any quorum-finalized network height.
pub fn anchor_consensus_floor_with_quorum_signatures(
    guard: &DoubleSignGuard,
    network_id: u32,
    header_index: u32,
    header_sign_data: &[u8],
    committee_pubkeys_compressed: &[[u8; 33]],
    sigs: &[(usize, [u8; 64])],
) -> Result<u32, DoubleSignError> {
    let n = committee_pubkeys_compressed.len();
    if n == 0 {
        return Err(DoubleSignError::InvalidQuorumAnchor(
            "committee public key list is empty".to_string(),
        ));
    }
    let f = (n - 1) / 3;
    let quorum = n - f;
    let mut seen = std::collections::BTreeSet::new();
    let mut valid_count = 0usize;
    for &(idx, ref sig) in sigs {
        if idx >= n {
            return Err(DoubleSignError::InvalidQuorumAnchor(format!(
                "validator index {idx} out of range for committee size {n}"
            )));
        }
        if !seen.insert(idx) {
            continue;
        }
        let pubkey = &committee_pubkeys_compressed[idx];
        let ok = neo_cryptography::Secp256r1Crypto::verify(header_sign_data, sig, pubkey)
            .unwrap_or(false);
        if ok {
            valid_count += 1;
        }
    }
    if valid_count < quorum {
        return Err(DoubleSignError::InvalidQuorumAnchor(format!(
            "insufficient valid committee signatures: {valid_count}/{quorum} required (n={n})"
        )));
    }
    guard.advance_consensus_floor(network_id, header_index)?;
    Ok(header_index)
}

fn to_hex(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watermark_fence_survives_compaction_until_the_last_owner_exits() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watermark.jsonl");
        let guard = Arc::new(DoubleSignGuard::open(&path).unwrap());
        let worker = Arc::clone(&guard);
        assert!(DoubleSignGuard::open(&path).is_err());
        let slot = WatermarkSlot::consensus(7, 21, 0, "COMMIT");
        guard.check_and_record(slot.clone(), [1; 32]).unwrap();
        guard.compact().unwrap();
        drop(guard);
        let snapshot = std::fs::read(&path).unwrap();
        assert!(DoubleSignGuard::open_with_window(&path, 10).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), snapshot);
        drop(worker);
        let reopened = DoubleSignGuard::open(&path).unwrap();
        assert!(matches!(
            reopened.check_and_record(slot, [2; 32]),
            Err(DoubleSignError::Equivocation { .. })
        ));
    }

    #[test]
    fn watermark_fence_rejects_an_occupied_lease_path_without_replaying() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watermark.jsonl");
        let lease = path.with_added_extension("lease");
        std::fs::write(&lease, b"other data").unwrap();
        std::fs::write(&path, b"torn tail").unwrap();
        assert!(DoubleSignGuard::open(&path).is_err());
        assert!(DoubleSignGuard::open(&lease).is_err());
        assert_eq!(std::fs::read(&lease).unwrap(), b"other data");
        assert_eq!(std::fs::read(&path).unwrap(), b"torn tail");
    }

    #[test]
    fn watermark_fence_refuses_to_create_a_replacement_for_a_missing_journal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watermark.jsonl");
        let guard = DoubleSignGuard::open(&path).unwrap();
        guard
            .check_and_record(WatermarkSlot::state_root(7, 12), [3; 32])
            .unwrap();
        drop(guard);
        let previous = path.with_extension("previous");
        std::fs::rename(&path, &previous).unwrap();
        assert!(DoubleSignGuard::open(&path).is_err());
        assert!(!path.exists());
        std::fs::rename(previous, &path).unwrap();
        assert_eq!(
            DoubleSignGuard::open(&path)
                .unwrap()
                .highest_state_root_index(7),
            Some(12)
        );
    }

    #[test]
    fn state_messages_have_independent_slots_and_one_durable_floor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watermarks.jsonl");
        let slots = |i| {
            [
                WatermarkSlot::state_root(7, i),
                WatermarkSlot::state_root_vote(7, i),
                WatermarkSlot::state_root_announcement(7, i),
            ]
        };
        let guard = DoubleSignGuard::open_with_window(&path, 10).unwrap();
        for (n, slot) in slots(100).into_iter().enumerate() {
            guard.check_and_record(slot, [n as u8; 32]).unwrap();
        }
        guard.compact().unwrap();
        drop(guard);
        let guard = DoubleSignGuard::open_with_window(&path, 10).unwrap();
        for (n, slot) in slots(100).into_iter().enumerate() {
            guard.check_and_record(slot.clone(), [n as u8; 32]).unwrap();
            assert!(matches!(
                guard.check_and_record(slot, [99; 32]),
                Err(DoubleSignError::Equivocation { .. })
            ));
        }
        guard
            .check_and_record(WatermarkSlot::state_root_announcement(7, 110), [3; 32])
            .unwrap();
        guard.compact().unwrap();
        drop(guard);
        let guard = DoubleSignGuard::open_with_window(&path, 10).unwrap();
        for slot in slots(100) {
            assert!(matches!(
                guard.check_and_record(slot, [4; 32]),
                Err(DoubleSignError::BelowAnchoredFloor { .. })
            ));
        }
        assert_eq!(guard.highest_state_root_index(7), Some(110));
        assert_eq!(guard.highest_consensus_height(7), None);
    }

    #[test]
    fn double_sign_guard_blocks_consensus_and_state_root_equivocation_across_restarts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("double-sign-watermark.log");
        let d1 = [0x11u8; 32];
        let d2 = [0x22u8; 32];

        {
            let guard = DoubleSignGuard::open(&path).expect("open");
            let c_slot = WatermarkSlot::consensus(860_833_102, 100, 0, "COMMIT");
            let sr_slot = WatermarkSlot::state_root(860_833_102, 99);

            guard
                .check_and_record(c_slot.clone(), d1)
                .expect("first consensus sign");
            // Same slot + same digest is idempotent.
            guard
                .check_and_record(c_slot.clone(), d1)
                .expect("idempotent replay");
            // Different digest on same slot MUST fail closed!
            assert!(matches!(
                guard.check_and_record(c_slot, d2),
                Err(DoubleSignError::Equivocation { .. })
            ));
            // Same height + different phase is allowed.
            guard
                .check_and_record(
                    WatermarkSlot::consensus(860_833_102, 100, 0, "prepare_response"),
                    d2,
                )
                .expect("distinct phase");

            // StateRoot high-watermark equivocation protection.
            guard
                .check_and_record(sr_slot.clone(), d1)
                .expect("first state root");
            assert!(matches!(
                guard.check_and_record(sr_slot, d2),
                Err(DoubleSignError::Equivocation { .. })
            ));
            // Distinct network magic is isolated cleanly.
            guard
                .check_and_record(WatermarkSlot::state_root(894_710_606, 99), d2)
                .expect("distinct network");
        }

        // Reopen across simulated crash/restart: bindings and watermarks survive!
        let reopened = DoubleSignGuard::open(&path).expect("reopen");
        assert_eq!(reopened.highest_consensus_height(860_833_102), Some(100));
        assert_eq!(reopened.highest_state_root_index(860_833_102), Some(99));
        assert!(matches!(
            reopened.check_and_record(WatermarkSlot::consensus(860_833_102, 100, 0, "commit"), d2),
            Err(DoubleSignError::Equivocation { .. })
        ));
        assert!(matches!(
            reopened.check_and_record(WatermarkSlot::state_root(860_833_102, 99), d2),
            Err(DoubleSignError::Equivocation { .. })
        ));
    }

    #[test]
    fn quorum_state_anchor_blocks_rollback_double_signing_below_finalized_height() {
        use neo_wallets::KeyPair;

        let dir = tempfile::tempdir().expect("tempdir");
        // Simulate a cold-start empty watermark file restored by a rollback attack.
        let rolled_back_guard = DoubleSignGuard::open(&dir.path().join("rolled-back.log"))
            .expect("open rolled-back guard");

        let keys: Vec<KeyPair> = (1u8..=4)
            .map(|seed| KeyPair::from_private_key(&[seed; 32]).expect("keypair"))
            .collect();
        let pubs: Vec<[u8; 33]> = keys
            .iter()
            .map(|k| k.public_key().clone().try_into().expect("33 bytes"))
            .collect();
        let header_sign_data = b"neo-n3-header-500-sign-data";
        let sigs: Vec<(usize, [u8; 64])> = keys
            .iter()
            .enumerate()
            .map(|(idx, k)| {
                let raw = k.sign(header_sign_data).expect("sign");
                (idx, raw.try_into().expect("64 bytes"))
            })
            .collect();

        // For n=4, f=1, quorum M=3: duplicate signer or 2 signatures MUST fail closed.
        let dup_two = vec![sigs[0], sigs[0], sigs[1]];
        assert!(
            anchor_consensus_floor_with_quorum_signatures(
                &rolled_back_guard,
                860_833_102,
                500,
                header_sign_data,
                &pubs,
                &dup_two,
            )
            .is_err()
        );
        assert_eq!(rolled_back_guard.consensus_floor(860_833_102), None);

        // Valid 3-of-4 committee quorum anchors monotonic floor at height 500.
        let three = vec![sigs[0], sigs[2], sigs[3]];
        let anchored = anchor_consensus_floor_with_quorum_signatures(
            &rolled_back_guard,
            860_833_102,
            500,
            header_sign_data,
            &pubs,
            &three,
        )
        .expect("3-of-4 anchors floor");
        assert_eq!(anchored, 500);
        assert_eq!(rolled_back_guard.consensus_floor(860_833_102), Some(500));

        // Heights <= 500 are refused even though the rolled-back file was empty.
        assert!(matches!(
            rolled_back_guard.check_and_record(
                WatermarkSlot::consensus(860_833_102, 499, 0, "commit"),
                [0xAA; 32],
            ),
            Err(DoubleSignError::BelowAnchoredFloor {
                attempted_height: 499,
                anchored_floor: 500,
                ..
            })
        ));
        assert!(matches!(
            rolled_back_guard.check_and_record(
                WatermarkSlot::consensus(860_833_102, 500, 0, "prepare_response"),
                [0xBB; 32],
            ),
            Err(DoubleSignError::BelowAnchoredFloor {
                attempted_height: 500,
                anchored_floor: 500,
                ..
            })
        ));

        // Height 501 (> anchored floor) is permitted.
        rolled_back_guard
            .check_and_record(
                WatermarkSlot::consensus(860_833_102, 501, 0, "commit"),
                [0xCC; 32],
            )
            .expect("height above quorum floor allowed");
    }

    #[test]
    fn sliding_window_prunes_slots_persists_floor_and_compacts_atomically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("window-watermark.jsonl");
        let net = 860_833_102u32;
        {
            let guard = DoubleSignGuard::open_with_window(&path, 16).expect("open");
            for h in 1u32..=60 {
                guard
                    .check_and_record(WatermarkSlot::consensus(net, h, 0, "commit"), [h as u8; 32])
                    .expect("record consensus");
            }
            // Only heights 45..=60 (16 entries) remain tracked; floor promoted to 44.
            assert_eq!(guard.tracked_slots(), 16);
            assert_eq!(guard.consensus_floor(net), Some(44));
            assert!(matches!(
                guard.check_and_record(WatermarkSlot::consensus(net, 44, 0, "commit"), [0xEE; 32]),
                Err(DoubleSignError::BelowAnchoredFloor {
                    attempted_height: 44,
                    anchored_floor: 44,
                    ..
                })
            ));
            let lines_written = guard.compact().expect("compact");
            assert_eq!(lines_written, 17); // 1 floor + 16 live slots
        }
        let raw_lines = std::fs::read_to_string(&path).unwrap().lines().count();
        assert_eq!(raw_lines, 17);

        let reopened = DoubleSignGuard::open_with_window(&path, 16).expect("reopen");
        assert_eq!(reopened.tracked_slots(), 16);
        assert_eq!(reopened.consensus_floor(net), Some(44));
        assert_eq!(reopened.highest_consensus_height(net), Some(60));
        assert!(matches!(
            reopened.check_and_record(WatermarkSlot::consensus(net, 20, 0, "commit"), [0xFF; 32]),
            Err(DoubleSignError::BelowAnchoredFloor {
                attempted_height: 20,
                anchored_floor: 44,
                ..
            })
        ));
        assert!(matches!(
            reopened.check_and_record(WatermarkSlot::consensus(net, 60, 0, "commit"), [0xAA; 32]),
            Err(DoubleSignError::Equivocation { .. })
        ));
    }

    #[test]
    fn block_and_dbft_commit_coexist_while_blocking_equivocation_and_state_vote_uses_state_floor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("r46_watermark.jsonl");
        let guard = DoubleSignGuard::open(&path).expect("open");
        let net = 860_833_102;

        // 1. Block header signature and dBFT Commit envelope at the same height H
        //    have distinct digests and MUST coexist without false equivocation.
        guard
            .check_and_record(WatermarkSlot::consensus(net, 100, 0, "block"), [0x11; 32])
            .expect("block sign succeeds");
        guard
            .check_and_record(
                WatermarkSlot::consensus(net, 100, 0, "dbft-commit"),
                [0x22; 32],
            )
            .expect("dbft-commit envelope at same height succeeds");
        // Equivocating either across views is still rejected.
        assert!(matches!(
            guard.check_and_record(WatermarkSlot::consensus(net, 100, 2, "block"), [0x33; 32]),
            Err(DoubleSignError::Equivocation { .. })
        ));
        assert!(matches!(
            guard.check_and_record(
                WatermarkSlot::consensus(net, 100, 3, "dbft-commit"),
                [0x44; 32]
            ),
            Err(DoubleSignError::Equivocation { .. })
        ));

        // 2. StateService Vote uses the state_root_floor domain, so anchoring
        //    consensus_floor at 2000 must NOT block lagging StateRootVote(100),
        //    and signing StateRootVote(5000) must NOT mutate consensus height/floor.
        guard
            .advance_consensus_floor(net, 2000)
            .expect("advance consensus floor");
        guard
            .check_and_record(WatermarkSlot::state_root_vote(net, 100), [0x55; 32])
            .expect("lagging state-root vote allowed despite higher consensus_floor");
        guard
            .check_and_record(WatermarkSlot::state_root_vote(net, 5000), [0x66; 32])
            .expect("state-root vote at 5000 succeeds");
        assert_eq!(guard.consensus_floor(net), Some(2000));
        assert_eq!(guard.highest_consensus_height(net), Some(100));
        assert!(matches!(
            guard.check_and_record(WatermarkSlot::state_root_vote(net, 5000), [0x77; 32]),
            Err(DoubleSignError::Equivocation { .. })
        ));
    }

    #[test]
    fn test_cross_commit_aliases() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("alias_wm.jsonl");
        let guard = DoubleSignGuard::open(&path).expect("open");
        let net = 860_833_102;

        guard
            .check_and_record(WatermarkSlot::consensus(net, 10, 0, "block"), [0x11; 32])
            .expect("block");
        // commit_block canonicalizes to block across views.
        guard
            .check_and_record(
                WatermarkSlot::consensus(net, 10, 2, "commit_block"),
                [0x11; 32],
            )
            .expect("same commit_block");
        assert!(matches!(
            guard.check_and_record(
                WatermarkSlot::consensus(net, 10, 1, "commit_block"),
                [0x99; 32]
            ),
            Err(DoubleSignError::Equivocation { .. })
        ));
        // commit_envelope canonicalizes to dbft-commit and may coexist with block.
        guard
            .check_and_record(
                WatermarkSlot::consensus(net, 10, 0, "dbft-commit"),
                [0x22; 32],
            )
            .expect("dbft-commit");
        assert!(matches!(
            guard.check_and_record(
                WatermarkSlot::consensus(net, 10, 2, "commit_envelope"),
                [0x88; 32]
            ),
            Err(DoubleSignError::Equivocation { .. })
        ));
        // Generic HTTPS "commit" conflicts with both "block" and "dbft-commit".
        assert!(matches!(
            guard.check_and_record(WatermarkSlot::consensus(net, 10, 0, "commit"), [0x33; 32]),
            Err(DoubleSignError::Equivocation { .. })
        ));
        // Reverse direction: HTTPS "commit" blocks conflicting gRPC "block" / "dbft-commit".
        guard
            .check_and_record(WatermarkSlot::consensus(net, 11, 0, "commit"), [0x44; 32])
            .expect("commit h=11");
        assert!(matches!(
            guard.check_and_record(WatermarkSlot::consensus(net, 11, 0, "block"), [0x55; 32]),
            Err(DoubleSignError::Equivocation { .. })
        ));
        assert!(matches!(
            guard.check_and_record(
                WatermarkSlot::consensus(net, 11, 0, "dbft-commit"),
                [0x66; 32]
            ),
            Err(DoubleSignError::Equivocation { .. })
        ));
        drop(guard);

        // Pre-upgrade legacy slot names are normalized on replay.
        let legacy = format!(
            "{{\"slot\":{{\"kind\":\"consensus\",\"network_id\":{net},\"block_height\":12,\"view_number\":3,\"phase\":\"commit_block\"}},\"digest\":[{}],\"slot_kind\":null}}\n",
            vec!["1"; 32].join(",")
        );
        let legacy_path = dir.path().join("legacy_wm.jsonl");
        std::fs::write(&legacy_path, legacy.replace(",\"slot_kind\":null", "")).unwrap();
        let reopened = DoubleSignGuard::open(&legacy_path).expect("reopen legacy");
        assert!(matches!(
            reopened.check_and_record(WatermarkSlot::consensus(net, 12, 0, "block"), [0x02; 32]),
            Err(DoubleSignError::Equivocation { .. })
        ));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_watermark_floor_blocks_at_or_below_and_allows_above() {
        let floor: u32 = kani::any();
        let height: u32 = kani::any();
        assert_eq!(is_height_blocked_by_floor(height, floor), height <= floor);
    }

    #[kani::proof]
    fn prove_watermark_floor_is_strictly_monotonic() {
        let f0: u32 = kani::any();
        let h1: u32 = kani::any();
        let h2: u32 = kani::any();
        let w: u32 = kani::any();
        let f1 = advance_floor_for_window(f0, h1, w);
        let f2 = advance_floor_for_window(f1, h2, w);
        assert!(f1 >= f0);
        assert!(f2 >= f1);
    }

    #[kani::proof]
    fn prove_watermark_prune_never_regresses_floor() {
        let initial_floor: u32 = kani::any();
        let highest: u32 = kani::any();
        let window: u32 = kani::any();
        let next = advance_floor_for_window(initial_floor, highest, window);
        let expected = if highest > window {
            initial_floor.max(highest - window)
        } else {
            initial_floor
        };
        assert_eq!(next, expected);
        // Any height at or below the retained floor stays permanently blocked.
        if next > 0 {
            assert!(is_height_blocked_by_floor(next, next));
            assert!(is_height_blocked_by_floor(next - 1, next));
        }
    }
}
