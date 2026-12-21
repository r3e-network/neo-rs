//! Closed-loop post-action outcome verifier and multi-step SRE escalation ladder.
//!
//! Tracks pending remediations with their baseline perception snapshot and
//! evaluates domain-specific recovery criteria once the observation window
//! elapses. Unresolved incidents escalate cleanly to the next playbook tier;
//! verified recoveries reset escalation state and feed episodic learning.

use crate::ai_agent::operations::OperationalAction;
use crate::ai_agent::perception::{AnomalyKind, NodePerceptionSnapshot};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

/// Default observation delay before verifying whether an SRE action resolved an issue.
pub const DEFAULT_VERIFICATION_DELAY_MS: u64 = 15_000;
/// Maximum retained historical verification verdicts.
const MAX_VERIFICATION_HISTORY: usize = 64;
/// Maximum autonomous escalation step (`0 -> 1 -> 2`).
pub const MAX_ESCALATION_STEP: u8 = 2;

/// One remediation awaiting domain-specific post-action outcome verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingVerification {
    /// Monotonic identifier.
    pub id: String,
    /// Anomaly this action attempted to resolve.
    pub anomaly: AnomalyKind,
    /// Executed action.
    pub action: OperationalAction,
    /// Optional target string.
    pub target: Option<String>,
    /// Escalation ladder step (`0`, `1`, or `2`).
    pub step: u8,
    /// Perception snapshot captured immediately prior to execution.
    pub baseline: NodePerceptionSnapshot,
    /// Earliest Unix ms at which the verifier evaluates the outcome.
    pub check_at_unix_ms: u64,
}

/// Completed outcome verdict emitted by [`OutcomeVerifier`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationOutcome {
    /// Matching pending verification identifier.
    pub id: String,
    /// Evaluated anomaly category.
    pub anomaly: AnomalyKind,
    /// Executed action.
    pub action: OperationalAction,
    /// Optional target string.
    pub target: Option<String>,
    /// Escalation step that ran.
    pub step: u8,
    /// Whether domain-specific recovery criteria were satisfied.
    pub resolved: bool,
    /// Node composite SLI score (basis points) captured before the action executed.
    #[serde(default)]
    pub pre_sli_bps: u16,
    /// Next escalated action to attempt if `!resolved && step < MAX_ESCALATION_STEP`.
    pub escalate_to: Option<OperationalAction>,
    /// Human-readable verification summary.
    pub summary: String,
    /// Timestamp when evaluated.
    pub verified_at_unix_ms: u64,
}

/// Evaluates whether executed SRE actions achieved measurable real-world recovery.
#[derive(Debug, Default)]
pub struct OutcomeVerifier {
    pending: Vec<PendingVerification>,
    history: VecDeque<VerificationOutcome>,
    escalation_steps: BTreeMap<AnomalyKind, u8>,
    next_seq: u64,
}

impl OutcomeVerifier {
    /// Creates an empty verifier.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current escalation step (`0..=2`) for `anomaly`.
    #[must_use]
    pub fn escalation_step(&self, anomaly: AnomalyKind) -> u8 {
        self.escalation_steps.get(&anomaly).copied().unwrap_or(0)
    }

    /// Registers a newly executed action for delayed outcome verification.
    pub fn track(
        &mut self,
        anomaly: AnomalyKind,
        action: OperationalAction,
        target: Option<String>,
        baseline: NodePerceptionSnapshot,
        now_unix_ms: u64,
        delay_ms: u64,
    ) -> PendingVerification {
        self.next_seq = self.next_seq.saturating_add(1);
        let step = self.escalation_step(anomaly);
        let entry = PendingVerification {
            id: format!("verify-{now_unix_ms}-{}", self.next_seq),
            anomaly,
            action,
            target,
            step,
            baseline,
            check_at_unix_ms: now_unix_ms.saturating_add(delay_ms),
        };
        if self.pending.len() >= 128 {
            self.pending.remove(0);
        }
        self.pending.push(entry.clone());
        entry
    }

    /// Evaluates all pending verifications due by `now_unix_ms`.
    pub fn evaluate_due(
        &mut self,
        current: &NodePerceptionSnapshot,
        now_unix_ms: u64,
    ) -> Vec<VerificationOutcome> {
        let mut due = Vec::new();
        let mut keep = Vec::with_capacity(self.pending.len());
        for item in self.pending.drain(..) {
            if now_unix_ms >= item.check_at_unix_ms {
                due.push(item);
            } else {
                keep.push(item);
            }
        }
        self.pending = keep;

        let mut outcomes = Vec::with_capacity(due.len());
        for item in due {
            let (resolved, detail) = check_domain_recovery(item.action, &item.baseline, current);
            let escalate_to = if resolved {
                self.escalation_steps.remove(&item.anomaly);
                None
            } else {
                let next_step = item.step.saturating_add(1).min(MAX_ESCALATION_STEP);
                self.escalation_steps.insert(item.anomaly, next_step);
                if item.step < MAX_ESCALATION_STEP {
                    next_escalation_action(item.anomaly, next_step)
                } else {
                    None
                }
            };
            let outcome = VerificationOutcome {
                id: item.id,
                anomaly: item.anomaly,
                action: item.action,
                target: item.target,
                step: item.step,
                resolved,
                pre_sli_bps: item.baseline.sli.overall_bps,
                escalate_to,
                summary: detail,
                verified_at_unix_ms: now_unix_ms,
            };
            if self.history.len() >= MAX_VERIFICATION_HISTORY {
                self.history.pop_front();
            }
            self.history.push_back(outcome.clone());
            outcomes.push(outcome);
        }
        outcomes
    }

    /// Snapshot of currently pending verifications.
    #[must_use]
    pub fn pending(&self) -> Vec<PendingVerification> {
        self.pending.clone()
    }

    /// Snapshot of recent completed verification outcomes.
    #[must_use]
    pub fn recent_outcomes(&self) -> Vec<VerificationOutcome> {
        self.history.iter().cloned().collect()
    }
}

fn check_domain_recovery(
    action: OperationalAction,
    base: &NodePerceptionSnapshot,
    curr: &NodePerceptionSnapshot,
) -> (bool, String) {
    match action {
        OperationalAction::BreakSyncStall => {
            let advanced = curr.chain.local_height > base.chain.local_height
                || curr.chain.header_lag_blocks < base.chain.header_lag_blocks;
            (
                advanced,
                format!(
                    "height {}->{} lag {}->{}",
                    base.chain.local_height,
                    curr.chain.local_height,
                    base.chain.header_lag_blocks,
                    curr.chain.header_lag_blocks
                ),
            )
        }
        OperationalAction::RefreshPeerSwarm => {
            let improved = curr.p2p.outbound_peers > base.p2p.outbound_peers
                || curr.p2p.connected_peers > base.p2p.connected_peers;
            (
                improved,
                format!(
                    "peers {}->{} outbound {}->{}",
                    base.p2p.connected_peers,
                    curr.p2p.connected_peers,
                    base.p2p.outbound_peers,
                    curr.p2p.outbound_peers
                ),
            )
        }
        OperationalAction::RelieveMemoryPressure => {
            let improved = curr.resources.memory_pressure_level
                < base.resources.memory_pressure_level
                || curr.resources.rss_mb < base.resources.rss_mb
                || curr.mempool.fill_ratio_bps.saturating_add(500) < base.mempool.fill_ratio_bps;
            (
                improved,
                format!(
                    "mem_lvl {}->{} rss_mb {}->{} pool_bps {}->{}",
                    base.resources.memory_pressure_level,
                    curr.resources.memory_pressure_level,
                    base.resources.rss_mb,
                    curr.resources.rss_mb,
                    base.mempool.fill_ratio_bps,
                    curr.mempool.fill_ratio_bps
                ),
            )
        }
        OperationalAction::EmergencyDiskHygiene => {
            let ok = curr.resources.disk_pressure_level <= base.resources.disk_pressure_level
                && curr.resources.free_disk_mb >= base.resources.free_disk_mb;
            (
                ok,
                format!(
                    "disk_lvl {}->{} free_mb {}->{}",
                    base.resources.disk_pressure_level,
                    curr.resources.disk_pressure_level,
                    base.resources.free_disk_mb,
                    curr.resources.free_disk_mb
                ),
            )
        }
        OperationalAction::BlacklistTransaction | OperationalAction::RaiseMempoolFeeFloor => {
            let ok = curr.mempool.recent_vm_fault_ratio_bps
                <= base.mempool.recent_vm_fault_ratio_bps
                && curr.mempool.fill_ratio_bps <= base.mempool.fill_ratio_bps;
            (
                ok,
                format!(
                    "fault_bps {}->{} pool_bps {}->{}",
                    base.mempool.recent_vm_fault_ratio_bps,
                    curr.mempool.recent_vm_fault_ratio_bps,
                    base.mempool.fill_ratio_bps,
                    curr.mempool.fill_ratio_bps
                ),
            )
        }
        OperationalAction::EnableMempoolAntiChurn => {
            let ok = curr.mempool.micro_bump_events_delta
                < base.mempool.micro_bump_events_delta.max(1)
                && curr.mempool.conflict_replacements_delta
                    <= base.mempool.conflict_replacements_delta;
            (
                ok,
                format!(
                    "micro_bumps {}->{} rbf_repl {}->{}",
                    base.mempool.micro_bump_events_delta,
                    curr.mempool.micro_bump_events_delta,
                    base.mempool.conflict_replacements_delta,
                    curr.mempool.conflict_replacements_delta
                ),
            )
        }
        OperationalAction::TightenRpcShield
        | OperationalAction::ThrottleRpcClientIp
        | OperationalAction::TightenRpcRateLimits => {
            let ok = curr.rpc.errors_per_sec <= base.rpc.errors_per_sec
                && curr.rpc.heavy_rejected_delta <= base.rpc.heavy_rejected_delta
                && curr.rpc.rate_limited_delta <= base.rpc.rate_limited_delta;
            (
                ok,
                format!(
                    "rpc_err {}->{} heavy_rej {}->{} rl_delta {}->{}",
                    base.rpc.errors_per_sec,
                    curr.rpc.errors_per_sec,
                    base.rpc.heavy_rejected_delta,
                    curr.rpc.heavy_rejected_delta,
                    base.rpc.rate_limited_delta,
                    curr.rpc.rate_limited_delta
                ),
            )
        }
        _ => {
            let ok = curr.sli.overall_bps >= base.sli.overall_bps;
            (
                ok,
                format!("sli_bps {}->{}", base.sli.overall_bps, curr.sli.overall_bps),
            )
        }
    }
}

/// Maps an unresolved anomaly at `next_step` to the next playbook tier.
#[must_use]
pub const fn next_escalation_action(
    anomaly: AnomalyKind,
    next_step: u8,
) -> Option<OperationalAction> {
    match (anomaly, next_step) {
        (AnomalyKind::SyncFrontierStall, 1) => Some(OperationalAction::BreakSyncStall),
        (AnomalyKind::SyncFrontierStall, 2) => Some(OperationalAction::RefreshPeerSwarm),
        (AnomalyKind::MemoryPressureHigh, 1) => Some(OperationalAction::RaiseMempoolFeeFloor),
        (AnomalyKind::MemoryPressureHigh, 2) => Some(OperationalAction::TightenRpcShield),
        (AnomalyKind::MempoolSpamFlood, 1) => Some(OperationalAction::RelieveMemoryPressure),
        (AnomalyKind::P2pEclipseRisk, 1) => Some(OperationalAction::RefreshPeerSwarm),
        (AnomalyKind::RpcIpFloodDos, 1) => Some(OperationalAction::TightenRpcRateLimits),
        (AnomalyKind::DistributedRpcDos, 1) => Some(OperationalAction::TightenRpcShield),
        (AnomalyKind::ToxicScriptBurst, 1) => Some(OperationalAction::RaiseMempoolFeeFloor),
        (AnomalyKind::MempoolFeeEscalationDos, 1) => Some(OperationalAction::RaiseMempoolFeeFloor),
        (AnomalyKind::MempoolFeeEscalationDos, 2) => Some(OperationalAction::RelieveMemoryPressure),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifier_marks_recovery_and_escalates_unresolved_stall() {
        let mut v = OutcomeVerifier::new();
        let mut base = NodePerceptionSnapshot::default();
        base.chain.local_height = 100;
        base.chain.header_lag_blocks = 20;
        base.sli.overall_bps = 6_200;
        v.track(
            AnomalyKind::SyncFrontierStall,
            OperationalAction::RefreshPeerSwarm,
            None,
            base.clone(),
            1_000,
            5_000,
        );
        let outcomes = v.evaluate_due(&base, 7_000);
        assert_eq!(outcomes.len(), 1);
        assert!(!outcomes[0].resolved);
        assert_eq!(outcomes[0].pre_sli_bps, 6_200);
        assert_eq!(
            outcomes[0].escalate_to,
            Some(OperationalAction::BreakSyncStall)
        );
        assert_eq!(v.escalation_step(AnomalyKind::SyncFrontierStall), 1);

        v.track(
            AnomalyKind::SyncFrontierStall,
            OperationalAction::BreakSyncStall,
            None,
            base.clone(),
            7_000,
            5_000,
        );
        let mut healed = base;
        healed.chain.local_height = 105;
        healed.chain.header_lag_blocks = 15;
        let outcomes = v.evaluate_due(&healed, 13_000);
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].resolved);
        assert_eq!(v.escalation_step(AnomalyKind::SyncFrontierStall), 0);
    }
}
