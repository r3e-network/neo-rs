//! Hash-chained episodic memory ledger and constitutionally bounded policy self-tuner.

use crate::ai_agent::chain_journal::{
    ChainJournal, ChainedRecord, GENESIS_HASH, RotationCheckpoint, RotationPolicy,
};
use crate::ai_agent::defense::DecisionOrigin;
use crate::ai_agent::operations::OperationalAction;
use crate::ai_agent::perception::{AdaptiveThresholds, AnomalyKind};
use crate::ai_agent::store_files::{StoreFileError, hash_json_value, valid_hash};
use crate::ai_agent::taint::redact_secrets_in_text;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use thiserror::Error;

const EPISODE_SCHEMA_VERSION: u16 = 1;
/// Maximum number of episodes kept in the in-memory recall window.
pub const MAX_MEMORY_EPISODES: usize = 512;
const MAX_SUMMARY_CHARS: usize = 512;

/// Outcome classification of a reversible defense lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeVerdict {
    /// Post-lease SLI improved meaningfully beyond noise.
    Improved,
    /// Post-lease SLI stayed roughly flat.
    Neutral,
    /// SLI regressed and the lease was automatically rolled back.
    DegradedAutoRolledBack,
    /// Operator kill switch terminated the lease.
    KillSwitched,
}

/// One hash-chained episodic memory record of a defense outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EpisodicRecord {
    /// Global monotonic record sequence.
    pub sequence: u64,
    /// Record timestamp in Unix milliseconds.
    pub timestamp_unix_ms: u64,
    /// Observed local blockchain height when the outcome closed.
    pub observed_height: u32,
    /// Anomaly class addressed.
    pub anomaly: AnomalyKind,
    /// Action executed.
    pub action: OperationalAction,
    /// Provenance of the defense decision.
    pub origin: DecisionOrigin,
    /// Elapsed lease duration in milliseconds.
    pub lease_duration_ms: u64,
    /// Overall node SLI before the action (`0..=10_000`).
    pub pre_sli_bps: u16,
    /// Overall node SLI after the action (`0..=10_000`).
    pub post_sli_bps: u16,
    /// Signed SLI delta (`post - pre`, in basis points).
    pub reward_bps: i32,
    /// Final verdict.
    pub verdict: EpisodeVerdict,
    /// Redacted, length-bounded human-readable outcome summary.
    pub summary: String,
    /// SHA-256 hash of the preceding record.
    pub previous_hash: String,
    /// SHA-256 hash of this record.
    pub episode_hash: String,
}

/// Aggregate snapshot of the episodic memory ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodicStats {
    /// Total episodes appended across the lifetime of the journal.
    pub total_episodes: u64,
    /// Episodes currently retained in the in-memory recall window.
    pub retained_episodes: usize,
    /// Count of episodes classified as [`EpisodeVerdict::Improved`].
    pub improved_count: u64,
    /// Count of episodes classified as [`EpisodeVerdict::DegradedAutoRolledBack`].
    pub auto_rollback_count: u64,
    /// Current SHA-256 tail hash of the ledger.
    pub tail_hash: String,
}

/// Input payload describing a single completed defense outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeInput {
    /// Outcome timestamp in Unix milliseconds.
    pub timestamp_unix_ms: u64,
    /// Local blockchain height at outcome time.
    pub observed_height: u32,
    /// Anomaly category that triggered the lease.
    pub anomaly: AnomalyKind,
    /// Executed defensive action.
    pub action: OperationalAction,
    /// Decision provenance.
    pub origin: DecisionOrigin,
    /// Duration the lease remained active in milliseconds.
    pub lease_duration_ms: u64,
    /// Pre-action overall SLI (`0..=10_000`).
    pub pre_sli_bps: u16,
    /// Post-action overall SLI (`0..=10_000`).
    pub post_sli_bps: u16,
    /// Outcome verdict.
    pub verdict: EpisodeVerdict,
    /// Free-text summary (redacted before persistence).
    pub summary: String,
}

/// Errors produced by [`EpisodicMemoryLedger`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EpisodicError {
    /// Underlying file or storage handle is unavailable.
    #[error("episodic ledger unavailable")]
    Unavailable,
    /// JSON serialization or hashing failed.
    #[error("episodic ledger serialization failed")]
    Serialization,
    /// Rotation options are invalid.
    #[error("episodic ledger options invalid")]
    InvalidOptions,
    /// Schema version mismatch on replay.
    #[error("unsupported episodic schema version: {0}")]
    UnsupportedVersion(u16),
    /// Hash-chain verification failed at the given sequence.
    #[error("episodic ledger chain broken at sequence {0}")]
    BrokenJournal(u64),
}

impl StoreFileError for EpisodicError {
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EpisodeJournalEntry {
    schema_version: u16,
    sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rotation: Option<RotationCheckpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    record: Option<EpisodicRecord>,
    previous_hash: String,
    entry_hash: String,
}

fn hash_episode_record(record: &EpisodicRecord) -> Result<String, EpisodicError> {
    #[derive(Serialize)]
    struct Material<'a> {
        sequence: u64,
        timestamp_unix_ms: u64,
        observed_height: u32,
        anomaly: AnomalyKind,
        action: OperationalAction,
        origin: DecisionOrigin,
        lease_duration_ms: u64,
        pre_sli_bps: u16,
        post_sli_bps: u16,
        reward_bps: i32,
        verdict: EpisodeVerdict,
        summary: &'a str,
        previous_hash: &'a str,
    }
    let hash = hash_json_value::<EpisodicError>(&Material {
        sequence: record.sequence,
        timestamp_unix_ms: record.timestamp_unix_ms,
        observed_height: record.observed_height,
        anomaly: record.anomaly,
        action: record.action,
        origin: record.origin,
        lease_duration_ms: record.lease_duration_ms,
        pre_sli_bps: record.pre_sli_bps,
        post_sli_bps: record.post_sli_bps,
        reward_bps: record.reward_bps,
        verdict: record.verdict,
        summary: &record.summary,
        previous_hash: &record.previous_hash,
    })?;
    if !valid_hash(&hash) {
        return Err(EpisodicError::Serialization);
    }
    Ok(hash)
}

impl ChainedRecord for EpisodeJournalEntry {
    type Error = EpisodicError;

    const SCHEMA_VERSION: u16 = EPISODE_SCHEMA_VERSION;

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

    fn compute_hash(&self) -> Result<String, EpisodicError> {
        #[derive(Serialize)]
        struct RecordMat<'a> {
            schema_version: u16,
            sequence: u64,
            record: &'a EpisodicRecord,
            previous_hash: &'a str,
        }
        #[derive(Serialize)]
        struct RotationMat<'a> {
            schema_version: u16,
            sequence: u64,
            rotation: &'a RotationCheckpoint,
            previous_hash: &'a str,
        }
        let hash = match (&self.rotation, &self.record) {
            (Some(rotation), None) => hash_json_value::<EpisodicError>(&RotationMat {
                schema_version: self.schema_version,
                sequence: self.sequence,
                rotation,
                previous_hash: &self.previous_hash,
            })?,
            (None, Some(record)) => hash_json_value::<EpisodicError>(&RecordMat {
                schema_version: self.schema_version,
                sequence: self.sequence,
                record,
                previous_hash: &self.previous_hash,
            })?,
            _ => return Err(EpisodicError::Serialization),
        };
        if !valid_hash(&hash) {
            return Err(EpisodicError::Serialization);
        }
        Ok(hash)
    }

    fn rotation_checkpoint(sequence: u64, tail_hash: &str) -> Result<Self, EpisodicError> {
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

/// Append-only, optionally durable, hash-chained episodic memory ledger with keyword/BM25 recall.
#[derive(Debug)]
pub struct EpisodicMemoryLedger {
    journal: Option<ChainJournal>,
    window: VecDeque<EpisodicRecord>,
    total_episodes: u64,
    improved_count: u64,
    auto_rollback_count: u64,
    tail_hash: String,
}

impl Default for EpisodicMemoryLedger {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl EpisodicMemoryLedger {
    /// Creates an in-memory episodic memory ledger without disk persistence.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            journal: None,
            window: VecDeque::new(),
            total_episodes: 0,
            improved_count: 0,
            auto_rollback_count: 0,
            tail_hash: GENESIS_HASH.to_owned(),
        }
    }

    /// Opens or creates a durable rotated hash-chained episodic ledger at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, EpisodicError> {
        let mut window = VecDeque::new();
        let mut total_episodes = 0_u64;
        let mut improved_count = 0_u64;
        let mut auto_rollback_count = 0_u64;
        let mut tail_hash = GENESIS_HASH.to_owned();
        let mut seen_first_record = false;
        let journal = ChainJournal::open::<EpisodeJournalEntry, _>(
            path.as_ref(),
            RotationPolicy::default(),
            |entry, pruned| {
                if let Some(record) = &entry.record {
                    let expected = hash_episode_record(record)?;
                    let valid_prev_hash = valid_hash(&record.previous_hash);
                    if expected != record.episode_hash
                        || (pruned && !seen_first_record && record.sequence >= entry.sequence)
                        || (!pruned && record.sequence > entry.sequence)
                    {
                        return Err(EpisodicError::BrokenJournal(entry.sequence));
                    }
                    if pruned && !seen_first_record {
                        // Oldest retained generation starts after a RotationCheckpoint:
                        // inner sequence must be >= 1 and strictly less than outer entry sequence.
                        if record.sequence == 0 || !valid_prev_hash {
                            return Err(EpisodicError::BrokenJournal(entry.sequence));
                        }
                        total_episodes = record
                            .sequence
                            .checked_add(1)
                            .ok_or(EpisodicError::BrokenJournal(entry.sequence))?;
                    } else if record.sequence != total_episodes || record.previous_hash != tail_hash
                    {
                        return Err(EpisodicError::BrokenJournal(entry.sequence));
                    } else {
                        total_episodes = total_episodes
                            .checked_add(1)
                            .ok_or(EpisodicError::BrokenJournal(entry.sequence))?;
                    }
                    seen_first_record = true;
                    tail_hash.clone_from(&record.episode_hash);
                    match record.verdict {
                        EpisodeVerdict::Improved => {
                            improved_count = improved_count.saturating_add(1);
                        }
                        EpisodeVerdict::DegradedAutoRolledBack => {
                            auto_rollback_count = auto_rollback_count.saturating_add(1);
                        }
                        EpisodeVerdict::Neutral | EpisodeVerdict::KillSwitched => {}
                    }
                    if window.len() >= MAX_MEMORY_EPISODES {
                        window.pop_front();
                    }
                    window.push_back(record.clone());
                }
                Ok(())
            },
        )?;
        if journal.next_sequence() > 0 && !seen_first_record {
            return Err(EpisodicError::BrokenJournal(journal.next_sequence()));
        }
        Ok(Self {
            journal: Some(journal),
            window,
            total_episodes,
            improved_count,
            auto_rollback_count,
            tail_hash,
        })
    }

    /// Appends a secret-redacted outcome record to the hash chain and recall window.
    pub fn append_outcome(&mut self, input: EpisodeInput) -> Result<EpisodicRecord, EpisodicError> {
        let next_total = self
            .total_episodes
            .checked_add(1)
            .ok_or(EpisodicError::BrokenJournal(self.total_episodes))?;
        let reward_bps = i32::from(input.post_sli_bps) - i32::from(input.pre_sli_bps);
        let scrubbed = redact_secrets_in_text(&input.summary);
        let summary: String = scrubbed.chars().take(MAX_SUMMARY_CHARS).collect();
        let mut record = EpisodicRecord {
            sequence: self.total_episodes,
            timestamp_unix_ms: input.timestamp_unix_ms,
            observed_height: input.observed_height,
            anomaly: input.anomaly,
            action: input.action,
            origin: input.origin,
            lease_duration_ms: input.lease_duration_ms,
            pre_sli_bps: input.pre_sli_bps,
            post_sli_bps: input.post_sli_bps,
            reward_bps,
            verdict: input.verdict,
            summary,
            previous_hash: self.tail_hash.clone(),
            episode_hash: String::new(),
        };
        record.episode_hash = hash_episode_record(&record)?;

        if let Some(journal) = &mut self.journal {
            let _ = journal.rotate_if_full::<EpisodeJournalEntry>()?;
            let mut entry = EpisodeJournalEntry {
                schema_version: EPISODE_SCHEMA_VERSION,
                sequence: journal.next_sequence(),
                rotation: None,
                record: Some(record.clone()),
                previous_hash: journal.tail_hash().to_owned(),
                entry_hash: String::new(),
            };
            journal.append(&mut entry)?;
        }

        self.tail_hash.clone_from(&record.episode_hash);
        self.total_episodes = next_total;
        match record.verdict {
            EpisodeVerdict::Improved => self.improved_count = self.improved_count.saturating_add(1),
            EpisodeVerdict::DegradedAutoRolledBack => {
                self.auto_rollback_count = self.auto_rollback_count.saturating_add(1);
            }
            EpisodeVerdict::Neutral | EpisodeVerdict::KillSwitched => {}
        }
        if self.window.len() >= MAX_MEMORY_EPISODES {
            self.window.pop_front();
        }
        self.window.push_back(record.clone());
        Ok(record)
    }

    /// Retrieves up to `limit` most relevant episodes ranked by BM25-style keyword relevance
    /// (empty query returns the most recent episodes newest-first).
    #[must_use]
    pub fn query_episodes(&self, query: &str, limit: usize) -> Vec<EpisodicRecord> {
        let cap = limit.min(MAX_MEMORY_EPISODES);
        if cap == 0 || self.window.is_empty() {
            return Vec::new();
        }
        let mut terms = query
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .filter(|t| !t.is_empty())
            .map(str::to_ascii_lowercase)
            .peekable();
        if terms.peek().is_none() {
            return self.window.iter().rev().take(cap).cloned().collect();
        }

        let docs: Vec<String> = self
            .window
            .iter()
            .map(|r| {
                format!(
                    "{:?} {:?} {:?} {:?} {}",
                    r.anomaly, r.action, r.origin, r.verdict, r.summary
                )
                .to_ascii_lowercase()
            })
            .collect();
        let n = docs.len() as f64;
        let avg_dl = (docs.iter().map(String::len).sum::<usize>() as f64 / n).max(1.0);
        let k1 = 1.2_f64;
        let b = 0.75_f64;

        // Each document contributes its term frequency once per query term.
        // Count documents with matches in the same pass instead of scanning
        // the entire window again for every hit. Keep the original term order,
        // including duplicates, so floating-point scoring and ties are stable.
        let mut scores = vec![0.0; docs.len()];
        let mut frequencies = vec![0; docs.len()];
        for term in terms {
            let mut matching = 0;
            for (doc, tf) in docs.iter().zip(&mut frequencies) {
                *tf = doc.matches(term.as_str()).count();
                matching += usize::from(*tf > 0);
            }
            if matching == 0 {
                continue;
            }
            let df = matching as f64;
            let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
            for ((score, doc), &count) in scores.iter_mut().zip(&docs).zip(&frequencies) {
                if count != 0 {
                    let tf = count as f64;
                    let dl = doc.len() as f64;
                    *score += idf * (tf * (k1 + 1.0)) / (tf + k1 * (1.0 - b + b * dl / avg_dl));
                }
            }
        }
        let mut scored: Vec<_> = scores
            .into_iter()
            .zip(&self.window)
            .filter_map(|(score, rec)| (score > 0.0).then_some((score, rec.sequence, rec)))
            .collect();

        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        scored
            .into_iter()
            .take(cap)
            .map(|(_, _, r)| r.clone())
            .collect()
    }

    /// Returns aggregate summary statistics for the episodic memory ledger.
    #[must_use]
    pub fn stats(&self) -> EpisodicStats {
        EpisodicStats {
            total_episodes: self.total_episodes,
            retained_episodes: self.window.len(),
            improved_count: self.improved_count,
            auto_rollback_count: self.auto_rollback_count,
            tail_hash: self.tail_hash.clone(),
        }
    }
}

/// Empirical arm statistics for one `(AnomalyKind, OperationalAction)` playbook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlaybookArmStats {
    /// Total observed lease outcomes.
    pub trials: u64,
    /// Exponentially weighted moving average SLI reward in basis points.
    pub ewma_reward_bps: i32,
    /// Number of outcomes that triggered automatic rollback due to SLI regression.
    pub auto_rollbacks: u64,
}

/// Bounded bandit-inspired tuner that adjusts [`AdaptiveThresholds`] inside [`AiConstitution`].
#[derive(Debug, Default)]
pub struct AdaptivePolicyTuner {
    arms: BTreeMap<(String, String), PlaybookArmStats>,
}

impl AdaptivePolicyTuner {
    /// Records one completed defense outcome and returns updated arm stats.
    ///
    /// When `allow_autonomous_tuning` is `true`, adjusts `thresholds` by small bounded
    /// steps and unconditionally clamps the result via [`AdaptiveThresholds::clamp_constitutional`].
    pub fn record_outcome(
        &mut self,
        anomaly: AnomalyKind,
        action: OperationalAction,
        reward_bps: i32,
        verdict: EpisodeVerdict,
        allow_autonomous_tuning: bool,
        thresholds: &mut AdaptiveThresholds,
    ) -> PlaybookArmStats {
        let key = (format!("{anomaly:?}"), format!("{action:?}"));
        let arm = self.arms.entry(key).or_default();
        arm.trials = arm.trials.saturating_add(1);
        if arm.trials == 1 {
            arm.ewma_reward_bps = reward_bps;
        } else {
            // Integer EWMA (alpha = 0.25): prevents overflow and stays deterministic.
            arm.ewma_reward_bps = (arm.ewma_reward_bps * 3 + reward_bps) / 4;
        }
        if verdict == EpisodeVerdict::DegradedAutoRolledBack {
            arm.auto_rollbacks = arm.auto_rollbacks.saturating_add(1);
        }
        let updated = *arm;

        if allow_autonomous_tuning {
            match verdict {
                EpisodeVerdict::DegradedAutoRolledBack => match anomaly {
                    AnomalyKind::P2pPeerMisbehavior | AnomalyKind::P2pEclipseRisk => {
                        thresholds.peer_misbehavior_score_threshold = thresholds
                            .peer_misbehavior_score_threshold
                            .saturating_sub(5);
                    }
                    AnomalyKind::MempoolSpamFlood | AnomalyKind::MempoolFeeEscalationDos => {
                        thresholds.mempool_spam_fill_bps =
                            thresholds.mempool_spam_fill_bps.saturating_add(250);
                        thresholds.mempool_defense_fee_bps =
                            thresholds.mempool_defense_fee_bps.saturating_sub(500);
                    }
                    AnomalyKind::RpcHeavySaturation
                    | AnomalyKind::RpcIpFloodDos
                    | AnomalyKind::DistributedRpcDos => {
                        thresholds.rpc_saturation_reject_threshold =
                            thresholds.rpc_saturation_reject_threshold.saturating_add(1);
                    }
                    AnomalyKind::ConsensusStall
                    | AnomalyKind::ExecutionFaultSpike
                    | AnomalyKind::SenderAdmissionBurst
                    | AnomalyKind::SyncFrontierStall
                    | AnomalyKind::MemoryPressureHigh
                    | AnomalyKind::DiskSpaceLow
                    | AnomalyKind::ToxicScriptBurst
                    | AnomalyKind::SubsystemDegraded => {}
                },
                EpisodeVerdict::Improved => match anomaly {
                    AnomalyKind::P2pPeerMisbehavior | AnomalyKind::P2pEclipseRisk => {
                        thresholds.peer_misbehavior_score_threshold = thresholds
                            .peer_misbehavior_score_threshold
                            .saturating_add(5);
                    }
                    AnomalyKind::MempoolSpamFlood | AnomalyKind::MempoolFeeEscalationDos => {
                        thresholds.mempool_defense_fee_bps =
                            thresholds.mempool_defense_fee_bps.saturating_add(500);
                    }
                    AnomalyKind::RpcHeavySaturation
                    | AnomalyKind::RpcIpFloodDos
                    | AnomalyKind::DistributedRpcDos => {
                        thresholds.rpc_saturation_reject_threshold =
                            thresholds.rpc_saturation_reject_threshold.saturating_sub(1);
                    }
                    AnomalyKind::ConsensusStall
                    | AnomalyKind::ExecutionFaultSpike
                    | AnomalyKind::SenderAdmissionBurst
                    | AnomalyKind::SyncFrontierStall
                    | AnomalyKind::MemoryPressureHigh
                    | AnomalyKind::DiskSpaceLow
                    | AnomalyKind::ToxicScriptBurst
                    | AnomalyKind::SubsystemDegraded => {}
                },
                EpisodeVerdict::Neutral | EpisodeVerdict::KillSwitched => {}
            }
            *thresholds = thresholds.clamp_constitutional();
        }

        updated
    }

    /// Returns the recorded stats for `(anomaly, action)` if present.
    #[must_use]
    pub fn arm_stats(
        &self,
        anomaly: AnomalyKind,
        action: OperationalAction,
    ) -> Option<PlaybookArmStats> {
        let key = (format!("{anomaly:?}"), format!("{action:?}"));
        self.arms.get(&key).copied()
    }

    /// Selects the highest-EWMA-reward candidate action with at least `min_trials`
    /// observed outcomes, excluding arms with `auto_rollbacks > 0` and non-positive reward.
    #[must_use]
    pub fn best_action(
        &self,
        anomaly: AnomalyKind,
        candidates: &[OperationalAction],
        min_trials: u64,
    ) -> Option<OperationalAction> {
        let mut best: Option<(i32, u64, OperationalAction)> = None;
        for &action in candidates {
            let Some(stats) = self.arm_stats(anomaly, action) else {
                continue;
            };
            if stats.trials < min_trials {
                continue;
            }
            if stats.auto_rollbacks > 0 && stats.ewma_reward_bps <= 0 {
                continue;
            }
            let key = (stats.ewma_reward_bps, stats.trials);
            if best.is_none_or(|(b_rew, b_trials, _)| key > (b_rew, b_trials)) {
                best = Some((stats.ewma_reward_bps, stats.trials, action));
            }
        }
        best.map(|(_, _, action)| action)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_agent::constitution::AiConstitution;

    fn episodes(summaries: impl IntoIterator<Item = String>) -> EpisodicMemoryLedger {
        let mut ledger = EpisodicMemoryLedger::in_memory();
        for summary in summaries {
            ledger
                .append_outcome(EpisodeInput {
                    timestamp_unix_ms: 1_000,
                    observed_height: 100,
                    anomaly: AnomalyKind::P2pPeerMisbehavior,
                    action: OperationalAction::QuarantinePeerIp,
                    origin: DecisionOrigin::DeterministicDetector,
                    lease_duration_ms: 60_000,
                    pre_sli_bps: 7_200,
                    post_sli_bps: 9_100,
                    verdict: EpisodeVerdict::Improved,
                    summary,
                })
                .unwrap();
        }
        ledger
    }

    #[test]
    fn episodic_query_preserves_term_weight_substrings_recency_and_window() {
        let ledger = episodes(["cat", "dog", "cat", "dog"].map(str::to_owned));
        let before = ledger.stats();
        let rank = |q, k| {
            ledger
                .query_episodes(q, k)
                .into_iter()
                .map(|r| r.sequence)
                .collect::<Vec<_>>()
        };
        assert_eq!(rank("CAT dog", 4), [3, 2, 1, 0]);
        assert_eq!(rank("cat dog cat", 4), [2, 0, 3, 1]);
        assert_eq!(rank("og", 4), [3, 1]);
        assert_eq!(rank("!!!", 2), [3, 2]);
        assert_eq!(rank("", usize::MAX), [3, 2, 1, 0]);
        assert!(rank("peers_unmatched", 4).is_empty());
        assert!(rank("peer", 0).is_empty());
        assert_eq!(ledger.stats(), before);

        let full = episodes((0..=MAX_MEMORY_EPISODES).map(|_| "common".to_string()));
        let all = full.query_episodes("common peer", usize::MAX);
        assert_eq!(all.len(), MAX_MEMORY_EPISODES);
        assert_eq!(all[0].sequence, MAX_MEMORY_EPISODES as u64);
        assert_eq!(all.last().unwrap().sequence, 1);
    }

    #[test]
    #[ignore = "offline synthetic episodic recall timings"]
    fn episodic_query_timing() {
        let ledger = episodes(
            (0..MAX_MEMORY_EPISODES).map(|i| format!("common flooding peer bucket_{}", i % 8)),
        );
        for query in [
            "",
            "peer",
            "bucket_3",
            "common PEER common bucket_2",
            "peer ".repeat(32).as_str(),
        ] {
            let mut timings = Vec::new();
            let mut seq_sum = 0;
            for _ in 0..7 {
                let start = std::time::Instant::now();
                let results = ledger.query_episodes(std::hint::black_box(query), 50);
                timings.push(start.elapsed().as_micros());
                seq_sum = results
                    .iter()
                    .enumerate()
                    .map(|(i, r)| (i as u64 + 1) * r.sequence)
                    .sum::<u64>();
            }
            timings.sort_unstable();
            eprintln!(
                "query_bytes={} median_us={} seq_sum={seq_sum}",
                query.len(),
                timings[3]
            );
        }
    }

    #[test]
    fn episodic_ledger_persists_hash_chain_redacts_secrets_and_ranks_queries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("diagnostics.jsonl.episodes");

        {
            let mut ledger = EpisodicMemoryLedger::open(&path).expect("open ledger");
            let r1 = ledger
                .append_outcome(EpisodeInput {
                    timestamp_unix_ms: 1_000,
                    observed_height: 100,
                    anomaly: AnomalyKind::P2pPeerMisbehavior,
                    action: OperationalAction::QuarantinePeerIp,
                    origin: DecisionOrigin::DeterministicDetector,
                    lease_duration_ms: 60_000,
                    pre_sli_bps: 7_200,
                    post_sli_bps: 9_100,
                    verdict: EpisodeVerdict::Improved,
                    summary: "isolated flooding peer bearer=sk-live-secret-token-value".to_owned(),
                })
                .expect("append r1");
            assert!(!r1.summary.contains("sk-live-secret-token-value"));
            assert!(r1.summary.contains("[REDACTED]"));

            ledger
                .append_outcome(EpisodeInput {
                    timestamp_unix_ms: 2_000,
                    observed_height: 101,
                    anomaly: AnomalyKind::MempoolSpamFlood,
                    action: OperationalAction::RaiseMempoolFeeFloor,
                    origin: DecisionOrigin::ExternalHermesMcp,
                    lease_duration_ms: 30_000,
                    pre_sli_bps: 8_000,
                    post_sli_bps: 6_500,
                    verdict: EpisodeVerdict::DegradedAutoRolledBack,
                    summary: "fee floor slowed valid tx propagation".to_owned(),
                })
                .expect("append r2");
        }

        // Reopen verifies the full SHA-256 hash chain.
        let reopened = EpisodicMemoryLedger::open(&path).expect("reopen verified ledger");
        let stats = reopened.stats();
        assert_eq!(stats.total_episodes, 2);
        assert_eq!(stats.improved_count, 1);
        assert_eq!(stats.auto_rollback_count, 1);

        let hits = reopened.query_episodes("flooding peer", 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].anomaly, AnomalyKind::P2pPeerMisbehavior);

        // Tampering fails closed.
        let raw = std::fs::read_to_string(&path).expect("read ledger");
        let tampered = raw.replace("valid tx propagation", "tampered payload");
        std::fs::write(&path, tampered).expect("write tampered");
        assert!(EpisodicMemoryLedger::open(&path).is_err());
    }

    #[test]
    fn adaptive_tuner_always_respects_constitutional_ceilings() {
        let mut tuner = AdaptivePolicyTuner::default();
        let mut thresholds = AdaptiveThresholds::default();

        for _ in 0..500 {
            tuner.record_outcome(
                AnomalyKind::MempoolSpamFlood,
                OperationalAction::RaiseMempoolFeeFloor,
                1_000,
                EpisodeVerdict::Improved,
                true,
                &mut thresholds,
            );
        }
        assert!(
            thresholds.mempool_defense_fee_bps
                <= AiConstitution::ABSOLUTE_MAX_MEMPOOL_FEE_FLOOR_BPS
        );

        for _ in 0..500 {
            tuner.record_outcome(
                AnomalyKind::MempoolSpamFlood,
                OperationalAction::RaiseMempoolFeeFloor,
                -2_000,
                EpisodeVerdict::DegradedAutoRolledBack,
                true,
                &mut thresholds,
            );
        }
        assert!(
            thresholds.mempool_defense_fee_bps >= AiConstitution::BASELINE_MEMPOOL_FEE_FLOOR_BPS
        );
        assert!(thresholds.mempool_spam_fill_bps <= 9_800);
    }

    #[test]
    fn adaptive_tuner_best_action_prefers_higher_reward_and_avoids_rolled_back_arms() {
        let mut tuner = AdaptivePolicyTuner::default();
        let mut thresholds = AdaptiveThresholds::default();
        let candidates = [
            OperationalAction::BreakSyncStall,
            OperationalAction::RefreshPeerSwarm,
        ];

        assert_eq!(
            tuner.best_action(AnomalyKind::SyncFrontierStall, &candidates, 2),
            None
        );

        for _ in 0..2 {
            tuner.record_outcome(
                AnomalyKind::SyncFrontierStall,
                OperationalAction::BreakSyncStall,
                -500,
                EpisodeVerdict::DegradedAutoRolledBack,
                false,
                &mut thresholds,
            );
            tuner.record_outcome(
                AnomalyKind::SyncFrontierStall,
                OperationalAction::RefreshPeerSwarm,
                400,
                EpisodeVerdict::Improved,
                false,
                &mut thresholds,
            );
        }

        assert_eq!(
            tuner.best_action(AnomalyKind::SyncFrontierStall, &candidates, 2),
            Some(OperationalAction::RefreshPeerSwarm)
        );
    }

    fn test_episode_input(ts: u64) -> EpisodeInput {
        EpisodeInput {
            timestamp_unix_ms: ts,
            observed_height: ts as u32,
            anomaly: AnomalyKind::SyncFrontierStall,
            action: OperationalAction::BreakSyncStall,
            origin: DecisionOrigin::DeterministicDetector,
            lease_duration_ms: 1000,
            pre_sli_bps: 8000,
            post_sli_bps: 8500,
            verdict: EpisodeVerdict::Improved,
            summary: "ok".to_owned(),
        }
    }

    fn write_entry(path: &Path, entry: &mut EpisodeJournalEntry) {
        entry.entry_hash = entry.compute_hash().unwrap();
        let line = serde_json::to_string(entry).unwrap();
        std::fs::write(path, format!("{line}\n")).unwrap();
    }

    #[test]
    fn episodic_ledger_rejects_bad_sequences_anchors_and_overflow() {
        let dir = tempfile::tempdir().unwrap();

        // Inner record sequence mismatch (gap).
        let gap_path = dir.path().join("gap.jsonl");
        let mut rec = EpisodicRecord {
            sequence: 5,
            timestamp_unix_ms: 1,
            observed_height: 1,
            anomaly: AnomalyKind::SyncFrontierStall,
            action: OperationalAction::BreakSyncStall,
            origin: DecisionOrigin::DeterministicDetector,
            lease_duration_ms: 1000,
            pre_sli_bps: 8000,
            post_sli_bps: 8500,
            reward_bps: 500,
            verdict: EpisodeVerdict::Improved,
            summary: "ok".to_owned(),
            previous_hash: GENESIS_HASH.to_owned(),
            episode_hash: String::new(),
        };
        rec.episode_hash = hash_episode_record(&rec).unwrap();
        let mut entry = EpisodeJournalEntry {
            schema_version: EPISODE_SCHEMA_VERSION,
            sequence: 0,
            rotation: None,
            record: Some(rec.clone()),
            previous_hash: GENESIS_HASH.to_owned(),
            entry_hash: String::new(),
        };
        write_entry(&gap_path, &mut entry);
        assert!(matches!(
            EpisodicMemoryLedger::open(&gap_path),
            Err(EpisodicError::BrokenJournal(0))
        ));

        // Pruned anchor with zero/invalid/uppercase prev hash, seq=0, u64::MAX, or seq == entry.sequence.
        for (rec_seq, prev_hash) in [
            (1u64, GENESIS_HASH.to_owned()),
            (1u64, "bad".to_owned()),
            (1u64, "A".repeat(64)),
            (u64::MAX, "a".repeat(64)),
            (0u64, GENESIS_HASH.to_owned()),
            (2u64, "a".repeat(64)),
        ] {
            let p = dir.path().join(format!(
                "pruned_{rec_seq}_{}.jsonl",
                prev_hash.chars().next().unwrap()
            ));
            let mut cp = EpisodeJournalEntry::rotation_checkpoint(1, &"c".repeat(64)).unwrap();
            cp.entry_hash = cp.compute_hash().unwrap();
            let mut r = rec.clone();
            r.sequence = rec_seq;
            r.previous_hash = prev_hash;
            r.episode_hash = hash_episode_record(&r).unwrap();
            let mut ev = EpisodeJournalEntry {
                schema_version: EPISODE_SCHEMA_VERSION,
                sequence: 2,
                rotation: None,
                record: Some(r),
                previous_hash: cp.entry_hash.clone(),
                entry_hash: String::new(),
            };
            ev.entry_hash = ev.compute_hash().unwrap();
            std::fs::write(
                &p,
                format!(
                    "{}\n{}\n",
                    serde_json::to_string(&cp).unwrap(),
                    serde_json::to_string(&ev).unwrap()
                ),
            )
            .unwrap();
            assert!(
                EpisodicMemoryLedger::open(&p).is_err(),
                "expected failure for seq={rec_seq}"
            );
        }

        // Checkpoint-only pruned journal must fail closed instead of resetting to genesis.
        let cp_only = dir.path().join("cp_only.jsonl");
        let mut cp = EpisodeJournalEntry::rotation_checkpoint(5, &"c".repeat(64)).unwrap();
        cp.entry_hash = cp.compute_hash().unwrap();
        std::fs::write(
            &cp_only,
            format!("{}\n", serde_json::to_string(&cp).unwrap()),
        )
        .unwrap();
        assert!(EpisodicMemoryLedger::open(&cp_only).is_err());

        // append_outcome rejects u64::MAX before mutating ledger.
        let mut ledger = EpisodicMemoryLedger::in_memory();
        ledger.total_episodes = u64::MAX;
        assert_eq!(
            ledger.append_outcome(test_episode_input(1)),
            Err(EpisodicError::BrokenJournal(u64::MAX))
        );
        assert_eq!(ledger.total_episodes, u64::MAX);
    }
}
