//! Exact, short-lived negative cache for local witness deadlines.
//!
//! A Neo transaction ID excludes witnesses. Do not turn a slow witness into
//! an address, contract, application script or even unsigned transaction ban.
//! Keep only fingerprints and metadata, never a retry queue or a payload.

use super::{
    BlacklistDimension, BlacklistMatch, FxHashMap, MAX_BLACKLIST_TTL_MS, Ordering, Transaction,
    TxAnomalyFirewall, UInt256,
};
use neo_cryptography::{Crypto, Hex};
use neo_primitives::codec::{BinaryWriter, Serializable, serializable::helper::serialize_array};
use neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE;
use serde::Serialize;
use std::sync::Weak;
use std::time::{Duration, Instant};

const STALLED_ADMISSION_GRACE: Duration = Duration::from_secs(5);
type WorkerWatch = (Instant, Weak<()>);

#[derive(Debug)]
struct AdmissionTimeout {
    digest: String,
    observed_ms: u64,
}

#[derive(Debug)]
struct WatchedAdmission {
    hash: UInt256,
    digest: String,
    observed_ms: u64,
    worker: WorkerWatch,
}

/// An identical retry must wait for this local lease to expire. Replaying
/// the transaction during the interval does not extend its lifetime.
pub const WITNESS_BAN_TTL_MS: u64 = 60_000;
/// Global bound on retained witness fingerprints, separate from operator holds.
pub const MAX_WITNESS_BANS: usize = 1_024;
const MAX_VARIANTS: usize = 4;
// Always retain automatic capacity, including one version per unsigned hash.
const MAX_EXTENDED: usize = 128;
const _: () = assert!(MAX_EXTENDED < MAX_WITNESS_BANS && WITNESS_BAN_TTL_MS < MAX_BLACKLIST_TTL_MS);
const ORIGIN: &str = "local_deadline";

/// Stage at which a complete, local witness verification budget elapsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WitnessPhase {
    /// Initial pool insertion, including preverified P2P transactions.
    Admission,
    /// Verification after the underlying snapshot changed.
    Reverification,
    /// Local primary's transaction selection.
    Proposal,
}

impl WitnessPhase {
    const fn label(self) -> &'static str {
        match self {
            Self::Admission => "admission",
            Self::Reverification => "reverification",
            Self::Proposal => "proposal",
        }
    }
}

/// A local cooldown on one signed encoding. It does not establish invalidity.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct WitnessBan {
    /// Lease identity, checked together with the transaction ID on release.
    pub id: u64,
    /// Hash of the unsigned Neo transaction.
    pub tx_hash: UInt256,
    /// Lowercase SHA-256 of the canonical, length-prefixed N3 witness array.
    pub witness_digest: String,
    /// Verification stage which first exhausted its budget.
    pub stage: &'static str,
    /// Unix time in milliseconds.
    pub created_at_ms: u64,
    /// Exclusive Unix deadline in milliseconds.
    pub expires_at_ms: u64,
    /// Best-effort count of matching retries refused by this node.
    pub hits: u64,
}

impl WitnessBan {
    fn extended(&self) -> bool {
        self.expires_at_ms.saturating_sub(self.created_at_ms) > WITNESS_BAN_TTL_MS
    }

    fn active(&self, now: u64) -> bool {
        self.created_at_ms <= now && now < self.expires_at_ms
    }
}

/// Why a requested extension could not be applied to a witness cooldown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WitnessExtensionError {
    /// The selected record is absent, expired or already extended.
    ChangedOrExpired,
    /// The live record is unchanged and can still be released.
    LimitReached,
    /// The proposed expiry does not fit in a Unix millisecond timestamp.
    InvalidDeadline,
}

impl WitnessExtensionError {
    /// Stable text returned by the original string-based API.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::ChangedOrExpired => "witness isolation changed or expired",
            Self::LimitReached => "witness isolation extension limit reached",
            Self::InvalidDeadline => "invalid witness isolation deadline",
        }
    }
}

fn fingerprint(tx: &Transaction) -> Option<String> {
    if tx.witnesses().is_empty() || tx.size() > MAX_TRANSACTION_SIZE {
        return None;
    }
    let mut writer = BinaryWriter::new();
    serialize_array(tx.witnesses(), &mut writer).ok()?;
    Some(Hex::encode(Crypto::sha256(writer.as_bytes())))
}

/// Cumulative local witness cooldown creations and matching checks.
#[derive(Clone, Copy, Debug, Default)]
pub struct WitnessBanTotals {
    admission: u64,
    reverification: u64,
    proposal: u64,
    /// Checks stopped by an active witness cooldown. Includes preflight
    /// checks and repeated submissions of the same signed encoding.
    pub hits: u64,
}

impl WitnessBanTotals {
    /// All three bounded metric labels are present, including zero counts.
    #[must_use]
    pub fn by_stage(self) -> [(&'static str, u64); 3] {
        [
            (WitnessPhase::Admission.label(), self.admission),
            (WitnessPhase::Reverification.label(), self.reverification),
            (WitnessPhase::Proposal.label(), self.proposal),
        ]
    }
}

#[derive(Debug, Default)]
pub(super) struct WitnessBans {
    // Hash lookup comes first; unrelated transactions never serialize witnesses.
    entries: FxHashMap<UInt256, Vec<WitnessBan>>,
    count: usize,
    created: WitnessBanTotals,
    // One isolated slow admission may be scheduler pressure. Permit a single
    // real retry (also used by the Oracle), not an unbounded replay loop.
    pending: FxHashMap<UInt256, Vec<AdmissionTimeout>>,
    // One weak reference per running admission. Keep these independent of
    // strike history so churn cannot evict the only evidence of a stuck job.
    watching: Vec<WatchedAdmission>,
}

impl WitnessBans {
    pub(super) fn len(&self) -> usize {
        self.count
    }

    fn iter(&self) -> impl Iterator<Item = &WitnessBan> {
        self.entries.values().flatten()
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.pending.is_empty() || !self.watching.is_empty()
    }

    fn is_observing(&self, hash: &UInt256) -> bool {
        self.pending.contains_key(hash) || self.watching.iter().any(|item| &item.hash == hash)
    }

    fn watch(&mut self, hash: UInt256, digest: String, now: u64, worker: WorkerWatch) {
        // Only live jobs can be retained. The pool reserves one slot per job.
        self.watching
            .retain(|item| item.worker.1.strong_count() > 0);
        if worker.1.strong_count() > 0
            && !self
                .watching
                .iter()
                .any(|item| item.worker.1.ptr_eq(&worker.1))
        {
            self.watching.push(WatchedAdmission {
                hash,
                digest,
                observed_ms: now,
                worker,
            });
        }
    }

    fn forget(&mut self, hash: &UInt256, digest: &str) -> bool {
        self.watching
            .retain(|item| &item.hash != hash || item.digest != digest);
        let Some(observations) = self.pending.get_mut(hash) else {
            return false;
        };
        let Some(index) = observations.iter().position(|event| event.digest == digest) else {
            return false;
        };
        observations.remove(index);
        if observations.is_empty() {
            self.pending.remove(hash);
        }
        true
    }

    fn prune_pending(&mut self, now: u64) {
        // A wall clock correction can invalidate evidence from two separate
        // requests, but cannot make a running job finish. The monotonic cap
        // on its lifetime is checked by the maintenance tick below.
        self.watching.retain(|item| {
            item.worker.1.strong_count() > 0
                && now.saturating_sub(item.observed_ms) < WITNESS_BAN_TTL_MS
        });
        self.pending.retain(|_, variants| {
            variants.retain(|event| {
                now.checked_sub(event.observed_ms)
                    .is_some_and(|elapsed| elapsed < WITNESS_BAN_TTL_MS)
            });
            !variants.is_empty()
        });
    }

    fn observe(
        &mut self,
        hash: UInt256,
        digest: &str,
        now: u64,
        worker: Option<WorkerWatch>,
    ) -> bool {
        self.prune_pending(now);
        if self.forget(&hash, digest) {
            return true;
        }
        if let Some(worker) = worker {
            self.watch(hash, digest.to_owned(), now, worker);
        }
        // At most 1,024 pending IDs and four recent encodings per ID.
        if self.pending.len() >= MAX_WITNESS_BANS
            && !self.pending.contains_key(&hash)
            && let Some(oldest) = self
                .pending
                .iter()
                .min_by_key(|(_, v)| v[0].observed_ms)
                .map(|(h, _)| *h)
        {
            self.pending.remove(&oldest);
        }
        let versions = self.pending.entry(hash).or_default();
        if versions.len() == MAX_VARIANTS {
            versions.remove(0);
        }
        versions.push(AdmissionTimeout {
            digest: digest.to_owned(),
            observed_ms: now,
        });
        false
    }

    pub(super) fn confirm(&mut self, hash: &UInt256) {
        self.pending.remove(hash);
        self.watching.retain(|item| &item.hash != hash);
        if let Some(leases) = self.entries.remove(hash) {
            self.count -= leases.len();
        }
    }

    pub(super) fn prune(&mut self, now: u64) -> usize {
        self.prune_pending(now);
        self.prune_leases(now)
    }

    fn prune_leases(&mut self, now: u64) -> usize {
        let mut removed = 0;
        self.entries.retain(|_, leases| {
            let before = leases.len();
            // Concurrent workers can sample the clock before another one
            // creates a lease. An older sample cannot revoke a newer ban.
            leases.retain(|lease| now < lease.expires_at_ms);
            removed += before - leases.len();
            !leases.is_empty()
        });
        self.count -= removed;
        removed
    }

    fn remove(&mut self, hash: &UInt256, id: u64) -> bool {
        let Some(leases) = self.entries.get_mut(hash) else {
            return false;
        };
        let Some(i) = leases.iter().position(|item| item.id == id) else {
            return false;
        };
        leases.remove(i);
        self.count -= 1;
        if leases.is_empty() {
            self.entries.remove(hash);
        }
        true
    }

    fn insert(&mut self, lease: WitnessBan, phase: WitnessPhase) {
        if let Some(bucket) = self.entries.get_mut(&lease.tx_hash)
            && bucket.len() == MAX_VARIANTS
        {
            // The per-hash limit on extensions leaves at least one automatic slot.
            let index = bucket
                .iter()
                .position(|e| !e.extended())
                .expect("reserved automatic witness slot");
            bucket.remove(index);
            self.count -= 1;
        }
        if self.count == MAX_WITNESS_BANS {
            let oldest = self
                .iter()
                .filter(|e| !e.extended())
                .min_by_key(|e| (e.expires_at_ms, e.id))
                .map(|e| (e.tx_hash, e.id));
            if let Some((hash, id)) = oldest {
                self.remove(&hash, id);
            }
        }
        self.entries.entry(lease.tx_hash).or_default().push(lease);
        self.count += 1;
        let total = match phase {
            WitnessPhase::Admission => &mut self.created.admission,
            WitnessPhase::Reverification => &mut self.created.reverification,
            WitnessPhase::Proposal => &mut self.created.proposal,
        };
        *total = total.saturating_add(1);
    }

    pub(super) fn find(&self, hash: &UInt256, tx: &Transaction, now: u64) -> Option<&WitnessBan> {
        let bucket = self.entries.get(hash)?;
        let digest = fingerprint(tx)?;
        bucket
            .iter()
            .find(|e| e.active(now) && e.witness_digest == digest)
    }
}

impl BlacklistMatch {
    /// Local backpressure must not be counted as an invalid witness or turn
    /// into a vote against another primary's proposal in the relay handler.
    pub fn admission_result(&self) -> neo_primitives::VerifyResult {
        if self.witness_only {
            neo_primitives::VerifyResult::UnableToVerify
        } else {
            neo_primitives::VerifyResult::PolicyFail
        }
    }
}

impl TxAnomalyFirewall {
    /// Match a pool removal to an exact active cooldown without recording a retry.
    pub(crate) fn witness_timeout_hash(&self, tx: &Transaction, now_ms: u64) -> Option<UInt256> {
        if self.active_entries.load(Ordering::Acquire) == 0 {
            return None;
        }
        let hash = tx.try_hash().ok()?;
        self.state
            .read()
            .witness_bans
            .find(&hash, tx, now_ms)
            .map(|ban| ban.tx_hash)
    }

    /// First timeout permits one normal retry. A successful retry clears
    /// only that version, even if the pool later evicts it for capacity.
    pub(crate) fn forget_admission_timeout(&self, hash: &UInt256, tx: &Transaction) {
        if !self.pending_witness.load(Ordering::Acquire)
            || !self.state.read().witness_bans.is_observing(hash)
        {
            return;
        }
        if let Some(digest) = fingerprint(tx) {
            let mut state = self.state.write();
            state.witness_bans.forget(hash, &digest);
            self.pending_witness
                .store(state.witness_bans.has_pending(), Ordering::Release);
        }
    }

    pub(crate) fn observe_admission_timeout(
        &self,
        tx: &Transaction,
        now_ms: u64,
        worker: Option<WorkerWatch>,
    ) {
        self.witness_timeout(tx, WitnessPhase::Admission, now_ms, true, worker);
    }

    /// A late start alone never counts towards two admission timeouts.
    /// Watch only the original job, for the same grace period as a timely start.
    pub(crate) fn watch_deferred_admission(
        &self,
        tx: &Transaction,
        now_ms: u64,
        worker: WorkerWatch,
    ) {
        let (Ok(hash), Some(digest)) = (tx.try_hash(), fingerprint(tx)) else {
            return;
        };
        let mut state = self.state.write();
        if state.witness_bans.find(&hash, tx, now_ms).is_none() {
            state.witness_bans.watch(hash, digest, now_ms, worker);
            self.pending_witness
                .store(state.witness_bans.has_pending(), Ordering::Release);
        }
    }

    /// A first timeout normally permits a retry. A job still occupying its
    /// original slot after a full grace period cannot complete a second check.
    /// Promote that observation once, under the same lock as confirmation and
    /// release. No worker ever receives a reference to the pool or firewall.
    pub(crate) fn isolate_stalled_admissions(&self, now_ms: u64, now: Instant) -> usize {
        if !self.pending_witness.load(Ordering::Acquire) {
            return 0;
        }
        let Some(expires_at_ms) = now_ms.checked_add(WITNESS_BAN_TTL_MS) else {
            return 0;
        };
        let mut state = self.state.write();
        state.witness_bans.prune_pending(now_ms);
        let mut stalled = Vec::new();
        state.witness_bans.watching.retain(|item| {
            let (start, worker) = &item.worker;
            let age = now.saturating_duration_since(*start);
            if age < STALLED_ADMISSION_GRACE {
                return true;
            }
            if age < Duration::from_millis(WITNESS_BAN_TTL_MS) && worker.strong_count() > 0 {
                stalled.push((item.hash, item.digest.clone()));
            }
            false
        });
        if !stalled.is_empty() {
            state.witness_bans.prune_leases(now_ms);
            for (tx_hash, witness_digest) in &stalled {
                state.witness_bans.forget(tx_hash, witness_digest);
                let lease = self.new_witness_ban(
                    *tx_hash,
                    witness_digest.clone(),
                    WitnessPhase::Admission,
                    now_ms,
                    expires_at_ms,
                );
                state.witness_bans.insert(lease, WitnessPhase::Admission);
            }
            self.active_entries
                .store(state.total_len(), Ordering::Release);
        }
        self.pending_witness
            .store(state.witness_bans.has_pending(), Ordering::Release);
        drop(state);
        for (tx_hash, _) in &stalled {
            tracing::warn!(target:"neo::mempool", %tx_hash, expires_at_ms, "admission witness is still running after the grace period, identical signed retries deferred");
        }
        stalled.len()
    }

    /// Register a local deadline, never a consensus verdict or a short batch tail.
    pub fn record_witness_timeout(
        &self,
        tx: &Transaction,
        phase: WitnessPhase,
        now_ms: u64,
    ) -> Option<WitnessBan> {
        self.witness_timeout(tx, phase, now_ms, false, None)
    }

    fn witness_timeout(
        &self,
        tx: &Transaction,
        phase: WitnessPhase,
        now_ms: u64,
        require_repeat: bool,
        worker: Option<WorkerWatch>,
    ) -> Option<WitnessBan> {
        let tx_hash = tx.try_hash().ok()?;
        let witness_digest = fingerprint(tx)?;
        let expires_at_ms = now_ms.checked_add(WITNESS_BAN_TTL_MS)?;
        let mut state = self.state.write();
        if let Some(existing) = state.witness_bans.entries.get(&tx_hash).and_then(|bucket| {
            bucket
                .iter()
                .find(|e| e.witness_digest == witness_digest && now_ms < e.expires_at_ms)
        }) {
            return existing.active(now_ms).then(|| existing.clone());
        }
        if require_repeat
            && !state
                .witness_bans
                .observe(tx_hash, &witness_digest, now_ms, worker)
        {
            self.pending_witness.store(true, Ordering::Release);
            return None;
        }
        let lease = self.new_witness_ban(tx_hash, witness_digest, phase, now_ms, expires_at_ms);
        state.witness_bans.prune(now_ms);
        state.witness_bans.forget(&tx_hash, &lease.witness_digest);
        self.pending_witness
            .store(state.witness_bans.has_pending(), Ordering::Release);
        state.witness_bans.insert(lease.clone(), phase);
        self.active_entries
            .store(state.total_len(), Ordering::Release);
        drop(state);
        tracing::warn!(target:"neo::mempool", %tx_hash, stage=lease.stage, expires_at_ms, "local witness verification deadline reached, identical signed retries deferred");
        Some(lease)
    }

    fn new_witness_ban(
        &self,
        tx_hash: UInt256,
        witness_digest: String,
        phase: WitnessPhase,
        now_ms: u64,
        expires_at_ms: u64,
    ) -> WitnessBan {
        WitnessBan {
            id: self.next_review_id(),
            stage: phase.label(),
            tx_hash,
            witness_digest,
            created_at_ms: now_ms,
            expires_at_ms,
            hits: 0,
        }
    }

    /// Active signed encodings, newest first. No transaction bytes are retained.
    #[must_use]
    pub fn witness_bans(&self, now_ms: u64) -> Vec<WitnessBan> {
        let mut items: Vec<_> = self
            .state
            .read()
            .witness_bans
            .iter()
            .filter(|e| e.active(now_ms))
            .cloned()
            .collect();
        items.sort_unstable_by_key(|e| std::cmp::Reverse((e.created_at_ms, e.id)));
        items
    }

    /// Count active cooldowns without copying metadata.
    #[must_use]
    pub fn witness_ban_count(&self, now_ms: u64) -> usize {
        self.witness_ban_metrics(now_ms).0
    }

    /// Sample active encodings and cumulative creations under the same read lock.
    #[must_use]
    pub fn witness_ban_metrics(&self, now_ms: u64) -> (usize, WitnessBanTotals) {
        let state = self.state.read();
        let bans = &state.witness_bans;
        (
            bans.iter().filter(|e| e.active(now_ms)).count(),
            WitnessBanTotals {
                hits: self.witness_hits.load(Ordering::Relaxed),
                ..bans.created
            },
        )
    }

    /// Extend a reviewed automatic cooldown once, for fifteen minutes from
    /// approval. The returned ID supersedes the previous one. There is no
    /// payload to resubmit, and this does not count as a new timeout.
    pub fn extend_witness_ban(
        &self,
        hash: &UInt256,
        id: u64,
        now_ms: u64,
    ) -> Result<WitnessBan, &'static str> {
        self.try_extend_witness_ban(hash, id, now_ms)
            .map_err(WitnessExtensionError::message)
    }

    /// Like [`Self::extend_witness_ban`], with a typed conflict for callers
    /// that need to distinguish exhausted capacity from a stale review.
    pub fn try_extend_witness_ban(
        &self,
        hash: &UInt256,
        id: u64,
        now_ms: u64,
    ) -> Result<WitnessBan, WitnessExtensionError> {
        let expires_at_ms = now_ms
            .checked_add(MAX_BLACKLIST_TTL_MS)
            .ok_or(WitnessExtensionError::InvalidDeadline)?;
        let mut state = self.state.write();
        let bans = &mut state.witness_bans;
        // Count unexpired reservations even if the wall clock moved backwards.
        let reserved = |entry: &&WitnessBan| entry.extended() && entry.expires_at_ms > now_ms;
        let full = bans.iter().filter(reserved).count() >= MAX_EXTENDED;
        let stale = WitnessExtensionError::ChangedOrExpired;
        let bucket = bans.entries.get_mut(hash).ok_or(stale)?;
        let slot = bucket
            .iter()
            .position(|e| e.id == id && e.active(now_ms) && !e.extended())
            .ok_or(stale)?;
        if full || bucket.iter().filter(reserved).count() >= MAX_VARIANTS - 1 {
            return Err(WitnessExtensionError::LimitReached);
        }
        let entry = &mut bucket[slot];
        entry.expires_at_ms = expires_at_ms;
        entry.id = self.next_review_id();
        let result = entry.clone();
        // Retire expired reservations atomically with their reuse, so a
        // clock correction cannot bring the old approval back over quota.
        if bans.prune_leases(now_ms) > 0 {
            self.active_entries
                .store(state.total_len(), Ordering::Release);
        }
        Ok(result)
    }

    /// Remove only the reviewed lease. A new submission still needs normal admission.
    pub fn release_witness_ban(&self, hash: &UInt256, id: u64, now_ms: u64) -> bool {
        let mut state = self.state.write();
        if !state.witness_bans.entries.get(hash).is_some_and(|bucket| {
            bucket
                .iter()
                .any(|entry| entry.id == id && entry.active(now_ms))
        }) {
            return false;
        }
        let removed = state.witness_bans.remove(hash, id);
        if removed {
            self.active_entries
                .store(state.total_len(), Ordering::Release);
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        removed
    }

    pub(super) fn record_witness_hit(&self, matched: &WitnessBan) {
        self.hits_total.fetch_add(1, Ordering::Relaxed);
        self.witness_hits.fetch_add(1, Ordering::Relaxed);
        if let Some(mut state) = self.state.try_write()
            && let Some(bucket) = state.witness_bans.entries.get_mut(&matched.tx_hash)
            && let Some(item) = bucket.iter_mut().find(|e| e.id == matched.id)
        {
            item.hits = item.hits.saturating_add(1);
        }
    }
}

impl From<&WitnessBan> for BlacklistMatch {
    fn from(matched: &WitnessBan) -> Self {
        let dimension = BlacklistDimension::TxHash(matched.tx_hash);
        BlacklistMatch {
            dimension,
            witness_only: true,
            target_display: dimension.display_spec(),
            reason: format!("witness_timeout_{}", matched.stage),
            origin: ORIGIN.into(),
            expires_at_ms: matched.expires_at_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mempool::tx_firewall::HoldDuration;
    use neo_primitives::{UInt160, VerifyResult, WitnessScope};
    use neo_protocol::payloads::{Signer, Witness};

    fn sample(nonce: u32, index: u8) -> Transaction {
        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::NONE)]);
        tx.set_script(vec![0x11]);
        tx.set_valid_until_block(100);
        tx.set_witnesses(vec![Witness::new_with_scripts(vec![index], vec![0x11])]);
        tx
    }

    #[test]
    fn stale_review_cannot_release_records_after_the_firewall_restarts() {
        let sample_records = |fw: &TxAnomalyFirewall| {
            let tx = sample(1, 0);
            let witness = fw
                .record_witness_timeout(&tx, WitnessPhase::Proposal, 10)
                .unwrap();
            let hold = fw
                .install_hold(
                    std::sync::Arc::new(tx),
                    true,
                    "review",
                    HoldDuration::Timed(10_000),
                    11,
                )
                .unwrap();
            (witness, hold)
        };
        let (previous, old_hold) = sample_records(&TxAnomalyFirewall::new());
        let fresh = TxAnomalyFirewall::new();
        let (current, hold) = sample_records(&fresh);
        let hash = current.tx_hash;
        assert_eq!(previous.tx_hash, hash);
        assert!(!fresh.release_witness_ban(&hash, previous.id, 13));
        assert!(fresh.take_hold(&hash, old_hold.id, 13).is_none());
        assert_eq!(fresh.revision(), 2);
        assert!(fresh.release_witness_ban(&hash, current.id, 14));
        assert!(fresh.take_hold(&hash, hold.id, 14).is_some());
    }

    #[test]
    fn extension_is_once_only_and_does_not_reset_hits_or_share_a_version() {
        let fw = TxAnomalyFirewall::new();
        let tx = sample(8, 1);
        let other = sample(8, 2);
        let hash = tx.hash();
        let first = fw
            .record_witness_timeout(&tx, WitnessPhase::Proposal, 42)
            .unwrap();
        fw.check_transaction(&tx, 43).unwrap();
        for when in [41, first.expires_at_ms] {
            assert!(fw.extend_witness_ban(&hash, first.id, when).is_err());
        }
        assert_eq!(fw.revision(), 1);
        let now = first.expires_at_ms - 1;
        let updated = fw.extend_witness_ban(&hash, first.id, now).unwrap();
        assert_eq!(updated.created_at_ms, 42);
        assert_eq!(updated.hits, 1);
        assert_ne!(first.id, updated.id);
        assert_eq!(updated.expires_at_ms, now + MAX_BLACKLIST_TTL_MS);
        assert!(!fw.release_witness_ban(&hash, first.id, now));
        for id in [first.id, updated.id] {
            assert!(fw.extend_witness_ban(&hash, id, now).is_err());
        }
        assert_eq!(
            fw.record_witness_timeout(&tx, WitnessPhase::Admission, now + 1),
            Some(updated.clone())
        );
        assert_eq!(fw.witness_ban_metrics(now).1.by_stage()[2].1, 1);
        assert_eq!(fw.revision(), 2);
        assert!(fw.check_transaction(&other, now + 1).is_none());
        assert!(
            fw.check_transaction(&tx, updated.expires_at_ms - 1)
                .is_some()
        );
        assert!(fw.check_transaction(&tx, updated.expires_at_ms).is_none());
        assert_eq!(fw.prune_expired(updated.expires_at_ms), 1);

        let last = u64::MAX - WITNESS_BAN_TTL_MS;
        let near_limit = fw
            .record_witness_timeout(&tx, WitnessPhase::Proposal, last)
            .unwrap();
        assert!(fw.extend_witness_ban(&hash, near_limit.id, last).is_err());
        assert_eq!(fw.witness_bans(last), vec![near_limit]);
    }

    #[test]
    fn late_timeout_with_an_earlier_clock_sample_cannot_evict_a_newer_approval() {
        let fw = TxAnomalyFirewall::new();
        let tx = sample(9, 1);
        let first = fw
            .record_witness_timeout(&tx, WitnessPhase::Proposal, 200)
            .unwrap();
        let approved = fw.extend_witness_ban(&tx.hash(), first.id, 200).unwrap();
        assert_eq!(fw.prune_expired(199), 0);
        assert!(
            fw.record_witness_timeout(&tx, WitnessPhase::Admission, 199)
                .is_none()
        );
        assert_eq!(fw.revision(), 2);
        assert_eq!(fw.witness_bans(201), vec![approved]);
    }

    #[test]
    fn approved_slot_reuse_does_not_revive_the_old_approval_on_clock_rollback() {
        let fw = TxAnomalyFirewall::new();
        let add = |index, now| {
            fw.record_witness_timeout(&sample(5, index), WitnessPhase::Proposal, now)
                .unwrap()
        };
        let extend = |lease: WitnessBan, now| {
            fw.extend_witness_ban(&lease.tx_hash, lease.id, now)
                .unwrap()
        };
        let first = extend(add(0, 5), 5);
        let near = first.expires_at_ms - 1;
        extend(add(1, near), near);
        extend(add(2, near), near);
        extend(add(3, near), near + 1);
        // Reused an expired reservation. A small clock correction cannot
        // turn the four versions into four live operator approvals.
        assert_eq!(fw.witness_ban_count(near), 3);
        assert_eq!(fw.active_count(), 3);
        add(4, near);
        assert_eq!(fw.witness_ban_count(near), MAX_VARIANTS);
        assert!(fw.check_transaction(&sample(5, 0), near).is_none());
    }

    #[test]
    fn extension_limits_keep_a_slot_for_automatic_isolation_and_protect_approvals() {
        let fw = TxAnomalyFirewall::new();
        let add = |nonce, index, now| {
            fw.record_witness_timeout(&sample(nonce, index), WitnessPhase::Proposal, now)
                .unwrap()
        };
        let extend =
            |lease: &WitnessBan, now| fw.try_extend_witness_ban(&lease.tx_hash, lease.id, now);
        let mut approvals = Vec::new();
        for i in 0..MAX_VARIANTS - 1 {
            approvals.push(extend(&add(0, i as u8, 10), 10).unwrap());
        }
        let fourth = add(0, 3, 10);
        assert_eq!(
            extend(&fourth, 10),
            Err(WitnessExtensionError::LimitReached)
        );
        let fifth = add(0, 4, 11);
        assert!(fw.check_transaction(&sample(0, 3), 11).is_none());
        assert!(fw.check_transaction(&sample(0, 4), 11).is_some());
        let mut nonce = 1;
        while approvals.len() < MAX_EXTENDED {
            approvals.push(extend(&add(nonce, 0, 11), 11).unwrap());
            nonce += 1;
        }
        let extra = add(nonce, 0, 11);
        assert_eq!(extend(&extra, 11), Err(WitnessExtensionError::LimitReached));
        // Replace all automatic slots close to expiry of the manual records,
        // when the manual deadlines would otherwise be the first evicted.
        let now = approvals[0].expires_at_ms - 1;
        for i in 1..=MAX_WITNESS_BANS {
            add(nonce + i as u32, 0, now);
        }
        assert_eq!(fw.witness_ban_count(now), MAX_WITNESS_BANS);
        assert!(!fw.release_witness_ban(&fifth.tx_hash, fifth.id, now));
        let list = fw.witness_bans(now);
        for record in &approvals {
            assert!(list.contains(record));
        }
        let candidate = add(nonce, 1, now);
        assert!(extend(&candidate, now).is_err());
        let approved = extend(&candidate, now + 1).unwrap();
        assert_eq!(fw.prune_committed_hashes([&approved.tx_hash]), 1);
        assert!(fw.check_transaction(&sample(nonce, 1), now + 1).is_none());
    }

    #[test]
    fn witness_ban_metrics_count_only_new_leases_across_retries_and_releases() {
        let fw = TxAnomalyFirewall::new();
        let tx = sample(3, 1);
        let counts = |now| {
            let (active, totals) = fw.witness_ban_metrics(now);
            assert_eq!(active, fw.witness_ban_count(now));
            (active, totals.by_stage().map(|(_, total)| total))
        };
        fw.observe_admission_timeout(&tx, 100, None);
        assert_eq!(counts(100), (0, [0, 0, 0]));
        fw.observe_admission_timeout(&tx, 101, None);
        assert_eq!(counts(101), (1, [1, 0, 0]));
        assert!(fw.check_transaction(&tx, 102).is_some());
        let first = fw
            .record_witness_timeout(&tx, WitnessPhase::Proposal, 103)
            .unwrap();
        assert_eq!(first.hits, 1);
        assert_eq!(counts(103), (1, [1, 0, 0]));
        let other = fw
            .record_witness_timeout(&sample(3, 2), WitnessPhase::Reverification, 104)
            .unwrap();
        assert_eq!(counts(104), (2, [1, 1, 0]));
        assert!(fw.release_witness_ban(&first.tx_hash, first.id, 105));
        assert_eq!(counts(105), (1, [1, 1, 0]));
        assert_eq!(fw.witness_ban_metrics(105).1.hits, 1);
        fw.record_witness_timeout(&tx, WitnessPhase::Proposal, 106)
            .unwrap();
        assert_eq!(counts(other.expires_at_ms - 1), (2, [1, 1, 1]));
        assert_eq!(counts(other.expires_at_ms), (1, [1, 1, 1]));
        let expired = 106 + WITNESS_BAN_TTL_MS;
        assert_eq!(counts(expired), (0, [1, 1, 1]));
        assert_eq!(fw.prune_expired(expired), 2);
        assert_eq!(counts(expired), (0, [1, 1, 1]));
        assert_eq!(fw.witness_ban_metrics(expired).1.hits, 1);
        fw.record_witness_timeout(&tx, WitnessPhase::Proposal, expired)
            .unwrap();
        assert_eq!(counts(expired), (1, [1, 1, 2]));
    }

    #[test]
    fn repeated_admission_timeout_is_local_and_exact_to_the_witnesses() {
        let fw = TxAnomalyFirewall::new();
        let slow = sample(1, 1);
        let corrected = sample(1, 2);
        assert_eq!(slow.hash(), corrected.hash());
        let before = fw.revision();
        fw.observe_admission_timeout(&slow, 123, None);
        assert_eq!(fw.revision(), before);
        assert!(fw.check_transaction(&slow, 125).is_none());
        fw.observe_admission_timeout(&slow, 130, None);
        assert!(fw.revision() > before);
        assert_eq!(fw.witness_ban_count(130), 1);
        assert!(!fw.is_tx_hash_blacklisted(&slow.hash(), 130));
        let entry = fw.check_transaction(&slow, 131).unwrap();
        assert_eq!(entry.admission_result(), VerifyResult::UnableToVerify);
        assert_eq!(entry.expires_at_ms, 130 + WITNESS_BAN_TTL_MS);
        assert!(fw.check_transaction(&corrected, 131).is_none());
        assert!(fw.check_transaction(&sample(2, 1), 132).is_none());
        assert!(fw.check_script_invocation(slow.script(), 132).is_none());
        let ban = fw.witness_bans(132).pop().unwrap();
        assert_eq!(
            (ban.stage, ban.hits, ban.witness_digest.len()),
            ("admission", 1, 64)
        );
        assert_eq!(
            fw.record_witness_timeout(&slow, WitnessPhase::Proposal, 140),
            Some(ban.clone())
        );
        assert!(fw.check_transaction(&slow, ban.expires_at_ms - 1).is_some());
        assert!(fw.check_transaction(&slow, ban.expires_at_ms).is_none());
        assert!(!fw.release_witness_ban(&ban.tx_hash, ban.id, ban.expires_at_ms));
        assert_eq!(fw.prune_expired(ban.expires_at_ms), 1);
        assert_eq!(fw.active_count(), 0);
        assert_eq!(fw.hits_total(), 2);
    }

    #[test]
    fn lease_release_preserves_other_versions_and_operator_rules() {
        let fw = TxAnomalyFirewall::new();
        let tx = sample(1, 0);
        let hash = tx.hash();
        let first = fw
            .record_witness_timeout(&tx, WitnessPhase::Proposal, 42)
            .unwrap();
        let second = fw
            .record_witness_timeout(&sample(1, 1), WitnessPhase::Reverification, 43)
            .unwrap();
        assert_eq!(fw.witness_bans(44), vec![second.clone(), first.clone()]);
        assert!(!fw.release_witness_ban(&sample(2, 1).hash(), first.id, 44));
        assert!(fw.release_witness_ban(&hash, first.id, 44));
        assert!(fw.check_transaction(&tx, 44).is_none());
        assert!(fw.check_transaction(&sample(1, 1), 44).is_some());
        let latest = fw
            .record_witness_timeout(&tx, WitnessPhase::Proposal, 45)
            .unwrap();
        assert!(!fw.release_witness_ban(&hash, first.id, 45));
        assert_ne!(latest.id, first.id);
        let held = fw
            .install_hold(
                std::sync::Arc::new(tx.clone()),
                true,
                "review",
                HoldDuration::Timed(10_000),
                46,
            )
            .unwrap();
        assert!(fw.release_witness_ban(&hash, latest.id, 47));
        assert_eq!(fw.operator_hold(&hash, 48).unwrap().id, held.id);
        assert_eq!(
            fw.check_transaction(&tx, 48).unwrap().admission_result(),
            VerifyResult::PolicyFail
        );
        assert_eq!(fw.prune_committed_hashes([&hash]), 2);
        assert!(fw.witness_bans(49).is_empty());
        assert_eq!(fw.active_count(), 0);
    }

    #[test]
    fn a_single_stalled_admission_is_isolated_once_after_a_full_grace_period() {
        let fw = TxAnomalyFirewall::new();
        let tx = sample(42, 3);
        let started = Instant::now();
        let running = std::sync::Arc::new(());
        let watch = Some((started, std::sync::Arc::downgrade(&running)));
        fw.observe_admission_timeout(&tx, 100, watch);
        let limit = started + STALLED_ADMISSION_GRACE;
        assert_eq!(
            fw.isolate_stalled_admissions(5100, limit - Duration::from_nanos(1)),
            0
        );
        assert!(fw.check_transaction(&tx, 5100).is_none());
        assert_eq!(fw.isolate_stalled_admissions(5100, limit), 1);
        let ban = fw.witness_bans(5100).pop().unwrap();
        assert_eq!(ban.stage, "admission");
        assert_eq!(ban.expires_at_ms, 5100 + WITNESS_BAN_TTL_MS);
        assert!(fw.check_transaction(&sample(42, 4), 5101).is_none());
        assert_eq!(
            fw.check_transaction(&tx, 5101).unwrap().admission_result(),
            VerifyResult::UnableToVerify
        );
        assert_eq!(
            fw.isolate_stalled_admissions(6000, limit + Duration::from_secs(1)),
            0
        );
        assert_eq!(fw.witness_ban_metrics(6000).1.admission, 1);
        assert!(fw.release_witness_ban(&tx.hash(), ban.id, 6001));
        assert_eq!(
            fw.isolate_stalled_admissions(7000, limit + Duration::from_secs(2)),
            0
        );
        assert!(fw.check_transaction(&tx, 7000).is_none());
        assert_eq!(std::sync::Arc::strong_count(&running), 1);
    }

    #[test]
    fn a_late_start_is_not_a_strike_and_only_live_work_can_escalate() {
        use std::sync::Arc;
        let fw = TxAnomalyFirewall::new();
        let tx = sample(50, 1);
        let start = Instant::now();
        let end = start + STALLED_ADMISSION_GRACE;
        let done = Arc::new(());
        fw.watch_deferred_admission(&tx, 100, (start, Arc::downgrade(&done)));
        drop(done);
        assert_eq!(fw.isolate_stalled_admissions(5100, end), 0);
        assert!(!fw.pending_witness.load(Ordering::Acquire));

        // A completed late start neither counts as the first real timeout
        // nor clears legitimate evidence when it happens between two.
        fw.observe_admission_timeout(&tx, 5101, None);
        assert_eq!(fw.witness_ban_count(5101), 0);
        let another = Arc::new(());
        fw.watch_deferred_admission(&tx, 5102, (end, Arc::downgrade(&another)));
        drop(another);
        assert_eq!(fw.witness_ban_count(5102), 0);
        fw.observe_admission_timeout(&tx, 5103, None);
        assert_eq!(fw.witness_ban_count(5103), 1);
    }

    #[test]
    fn a_clock_step_cannot_discard_a_live_watch_or_corroborate_two_strikes() {
        let fw = TxAnomalyFirewall::new();
        let started = Instant::now();
        let limit = started + STALLED_ADMISSION_GRACE;
        let timely = sample(61, 1);
        let delayed = sample(61, 2);
        let finished = sample(61, 3);
        let [a, b] = std::array::from_fn(|_| std::sync::Arc::new(()));
        let observed = 100_000;
        fw.observe_admission_timeout(
            &timely,
            observed,
            Some((started, std::sync::Arc::downgrade(&a))),
        );
        fw.watch_deferred_admission(&delayed, observed, (started, std::sync::Arc::downgrade(&b)));
        fw.observe_admission_timeout(&finished, observed, None);

        // The wall clock can step backwards between observation and cleanup.
        // Running slots are independent evidence. Unrelated completed timeouts
        // must not be counted together across that step.
        let earlier = observed - 3_942;
        fw.prune_expired(earlier);
        fw.observe_admission_timeout(&finished, earlier, None);
        assert_eq!(fw.witness_ban_count(earlier), 0);
        assert_eq!(
            fw.isolate_stalled_admissions(earlier, limit - Duration::from_nanos(1)),
            0
        );
        assert_eq!(fw.isolate_stalled_admissions(earlier, limit), 2);
        assert!(fw.check_transaction(&finished, earlier).is_none());
        for ban in fw.witness_bans(earlier) {
            assert_eq!(ban.created_at_ms, earlier);
            assert_eq!(ban.expires_at_ms, earlier + WITNESS_BAN_TTL_MS);
            assert!(fw.release_witness_ban(&ban.tx_hash, ban.id, earlier));
        }
        assert_eq!(
            fw.isolate_stalled_admissions(observed, limit + STALLED_ADMISSION_GRACE),
            0
        );
    }

    #[test]
    fn a_parked_job_survives_strike_eviction_but_not_confirmation_or_release() {
        use std::sync::Arc;
        let fw = TxAnomalyFirewall::new();
        let start = Instant::now();
        let limit = start + STALLED_ADMISSION_GRACE;
        let tx = sample(51, 1);
        let active = Arc::new(());
        fw.watch_deferred_admission(&tx, 100, (start, Arc::downgrade(&active)));
        // Re-observing the same job cannot reset the grace period.
        fw.watch_deferred_admission(&tx, 101, (limit, Arc::downgrade(&active)));
        let confirmed = sample(52, 1);
        let other = Arc::new(());
        fw.watch_deferred_admission(&confirmed, 102, (start, Arc::downgrade(&other)));
        fw.prune_committed_hashes([&confirmed.hash()]);

        let timely = sample(51, 2);
        let slow = Arc::new(());
        fw.observe_admission_timeout(&timely, 103, Some((start, Arc::downgrade(&slow))));
        for version in 3..=7 {
            fw.observe_admission_timeout(&sample(51, version), 104, None);
        }
        assert_eq!(
            fw.isolate_stalled_admissions(5100, limit - Duration::from_nanos(1)),
            0
        );
        assert_eq!(fw.isolate_stalled_admissions(5100, limit), 2);
        assert!(fw.check_transaction(&confirmed, 5100).is_none());
        assert!(fw.check_transaction(&sample(51, 3), 5100).is_none());
        for ban in fw.witness_bans(5100) {
            assert_eq!(ban.tx_hash, tx.hash());
            assert!(fw.release_witness_ban(&ban.tx_hash, ban.id, 5101));
        }
        assert_eq!(
            fw.isolate_stalled_admissions(5102, limit + STALLED_ADMISSION_GRACE),
            0
        );
        assert_eq!(fw.witness_ban_count(5102), 0);
    }

    #[test]
    fn completed_cleared_and_expired_admissions_cannot_escalate_later() {
        let started = Instant::now();
        let limit = started + STALLED_ADMISSION_GRACE;
        let fw = TxAnomalyFirewall::new();
        let [done, running, third, fourth] = std::array::from_fn(|_| std::sync::Arc::new(()));
        let txs = [1, 2, 3, 4].map(|nonce| sample(nonce, 1));
        for (tx, activity) in txs.iter().zip([&done, &running, &third, &fourth]) {
            fw.observe_admission_timeout(
                tx,
                100,
                Some((started, std::sync::Arc::downgrade(activity))),
            );
        }
        drop(done);
        fw.prune_committed_hashes([&txs[1].hash()]);
        fw.forget_admission_timeout(&txs[2].hash(), &txs[2]);
        let ban = fw
            .record_witness_timeout(&txs[3], WitnessPhase::Proposal, 101)
            .unwrap();
        assert!(fw.release_witness_ban(&txs[3].hash(), ban.id, 102));
        assert_eq!(fw.isolate_stalled_admissions(5100, limit), 0);
        let watch = Some((started, std::sync::Arc::downgrade(&running)));
        fw.observe_admission_timeout(&txs[1], 5101, watch.clone());
        assert_eq!(
            fw.isolate_stalled_admissions(5101 + WITNESS_BAN_TTL_MS, limit),
            0
        );
        fw.observe_admission_timeout(&txs[2], 100_000, watch);
        // Even when the wall clock went backwards, a watch that expired
        // on the monotonic clock must not create a new isolation.
        let expired = started + Duration::from_millis(WITNESS_BAN_TTL_MS);
        assert_eq!(fw.isolate_stalled_admissions(99_999, expired), 0);
        assert!(fw.witness_bans(100_001).is_empty());
        assert_eq!(fw.active_count(), 0);
    }

    #[test]
    fn incomplete_evidence_and_expired_observations_do_not_create_bans() {
        let fw = TxAnomalyFirewall::new();
        let tx = sample(1, 0);
        assert!(
            fw.record_witness_timeout(&tx, WitnessPhase::Proposal, u64::MAX)
                .is_none()
        );
        assert!(
            fw.record_witness_timeout(&Transaction::new(), WitnessPhase::Proposal, 0)
                .is_none()
        );
        fw.observe_admission_timeout(&tx, 0, None);
        fw.observe_admission_timeout(&tx, WITNESS_BAN_TTL_MS, None);
        fw.observe_admission_timeout(&sample(1, 1), WITNESS_BAN_TTL_MS + 1, None);
        assert_eq!(fw.witness_ban_count(WITNESS_BAN_TTL_MS + 2), 0);
        assert_eq!(fw.active_count(), 0);
    }

    #[test]
    fn admission_evidence_is_independent_for_each_encoding_and_cleared_on_commit() {
        let fw = TxAnomalyFirewall::new();
        let a = sample(9, 1);
        let b = sample(9, 2);
        for (i, tx) in [&a, &b, &a, &b].into_iter().enumerate() {
            fw.observe_admission_timeout(tx, 100 + i as u64, None);
        }
        assert_eq!(fw.witness_ban_count(103), 2);
        fw.prune_committed_hashes([&a.hash()]);
        fw.observe_admission_timeout(&a, 105, None);
        assert_eq!(fw.prune_committed_hashes([&a.hash()]), 0);
        fw.observe_admission_timeout(&a, 110, None);
        assert_eq!(fw.witness_ban_count(110), 0);
        fw.observe_admission_timeout(&a, 90, None);
        assert_eq!(
            fw.witness_ban_count(90),
            0,
            "backward clocks are not corroboration"
        );
    }

    #[test]
    fn a_successful_retry_clears_only_its_observation_and_bounds_pending_variants() {
        let fw = TxAnomalyFirewall::new();
        let tx = sample(8, 1);
        for version in 0..=MAX_VARIANTS {
            fw.observe_admission_timeout(&sample(8, version as u8), 1 + version as u64, None);
        }
        assert_eq!(
            fw.state.read().witness_bans.pending[&tx.hash()].len(),
            MAX_VARIANTS
        );
        fw.forget_admission_timeout(&tx.hash(), &tx);
        fw.observe_admission_timeout(&tx, 10, None);
        fw.observe_admission_timeout(&sample(8, 0), 11, None);
        assert_eq!(fw.witness_ban_count(12), 0);
        fw.observe_admission_timeout(&sample(8, 4), 13, None);
        assert_eq!(fw.witness_ban_count(13), 1);
        fw.prune_expired(13 + WITNESS_BAN_TTL_MS);
        assert!(!fw.pending_witness.load(Ordering::Acquire));
    }

    #[test]
    fn explicit_policy_is_not_inferred_from_free_form_origin() {
        let fw = TxAnomalyFirewall::new();
        let a = sample(7, 1);
        let target = BlacklistDimension::TxHash(a.hash());
        fw.blacklist(target, 10_000, "test", ORIGIN, false, 1);
        assert_eq!(
            fw.check_transaction(&a, 2).unwrap().admission_result(),
            VerifyResult::PolicyFail
        );
        fw.record_witness_timeout(&a, WitnessPhase::Proposal, 3);
        assert_eq!(
            fw.check_transaction(&a, 4).unwrap().admission_result(),
            VerifyResult::PolicyFail
        );
        assert_eq!(fw.witness_ban_metrics(4).1.hits, 0);
        assert!(fw.unblacklist(&target));
        assert_eq!(
            fw.check_transaction(&a, 5).unwrap().admission_result(),
            VerifyResult::UnableToVerify
        );
    }

    #[test]
    fn capped_cooldowns_evict_an_old_lease_without_displacing_operator_holds() {
        let fw = TxAnomalyFirewall::new();
        for i in 0..=MAX_WITNESS_BANS {
            fw.record_witness_timeout(&sample(i as u32, 0), WitnessPhase::Proposal, 10 + i as u64)
                .unwrap();
        }
        let now = 20 + MAX_WITNESS_BANS as u64;
        assert_eq!(fw.witness_ban_count(now), MAX_WITNESS_BANS);
        assert!(fw.check_transaction(&sample(0, 0), now).is_none());
        let shared = sample(9, 0);
        let hold = fw
            .install_hold(
                std::sync::Arc::new(sample(11, 0)),
                true,
                "active",
                HoldDuration::Timed(10_000),
                now,
            )
            .unwrap();
        for i in 1..=MAX_VARIANTS {
            fw.record_witness_timeout(&sample(9, i as u8), WitnessPhase::Proposal, now)
                .unwrap();
        }
        assert_eq!(fw.active_count(), MAX_WITNESS_BANS + 1);
        assert!(
            fw.operator_hold(&sample(11, 0).hash(), now)
                .is_some_and(|h| h.id == hold.id)
        );
        assert!(fw.check_transaction(&shared, now).is_none());
        assert_eq!(fw.prune_committed_hashes([&shared.hash()]), MAX_VARIANTS);
        let (active, totals) = fw.witness_ban_metrics(now);
        assert_eq!(active, MAX_WITNESS_BANS - MAX_VARIANTS);
        assert_eq!(
            totals.proposal,
            (MAX_WITNESS_BANS + 1 + MAX_VARIANTS) as u64
        );
        assert_eq!(
            fw.prune_expired(now + WITNESS_BAN_TTL_MS),
            MAX_WITNESS_BANS + 1 - MAX_VARIANTS
        );
        assert_eq!(fw.active_count(), 0);
    }
}
