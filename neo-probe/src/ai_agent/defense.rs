//! Reversible TTL-bounded defense lease manager enforcing [`AiConstitution`].

use crate::ai_agent::constitution::AiConstitution;
use crate::ai_agent::operations::OperationalAction;
use crate::ai_agent::perception::{AnomalyKind, NodeSliScore};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;

/// Provenance of an approved defensive action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionOrigin {
    /// Emitted directly by the node's deterministic anomaly detector.
    DeterministicDetector,
    /// Proposed by an integrated advisory model (e.g., Hermes) and approved by policy.
    GovernedModel,
    /// Proposed externally by an authenticated Hermes Agent over MCP 2.0 and approved by policy.
    ExternalHermesMcp,
}

/// Active TTL-bounded defensive mutation lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefenseLease {
    /// Unique lease identifier.
    pub lease_id: String,
    /// Action executed under this lease.
    pub action: OperationalAction,
    /// Optional target (e.g., banned peer IP).
    pub target: Option<String>,
    /// Origin that initiated the defense.
    pub origin: DecisionOrigin,
    /// Grant timestamp in Unix milliseconds.
    pub granted_at_unix_ms: u64,
    /// Expiry timestamp in Unix milliseconds.
    pub expires_at_unix_ms: u64,
    /// SLI score captured right before applying the mutation.
    pub pre_sli: NodeSliScore,
    /// Evidence record IDs authorizing this lease.
    pub evidence_ids: Vec<String>,
    /// Anomaly category that triggered this lease.
    pub anomaly: AnomalyKind,
}

/// Reason a [`DefenseLease`] was terminated and rolled back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackReason {
    /// Lease TTL expired naturally.
    Expired,
    /// Node kill switch was activated.
    KillSwitch,
    /// Overall SLI dropped past the constitutional regression threshold after observation.
    SliRegression,
}

/// Instruction to reverse an active [`DefenseLease`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRollback {
    /// Terminated lease snapshot.
    pub lease: DefenseLease,
    /// Inverse action to restore baseline posture.
    pub rollback_action: OperationalAction,
    /// Why the lease was revoked.
    pub reason: RollbackReason,
}

/// Reason [`DefenseLeaseManager::try_grant`] refused to issue a new lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefenseRejection {
    /// Action is not a reversible lease-governed defense.
    UnsupportedAction,
    /// Rolling 60-second constitutional action budget is exhausted.
    RateBudgetExhausted,
    /// Same action/target is still inside its cooldown window.
    TargetOnCooldown,
    /// Peer IP is constitutionally protected (loopback/private/seed/trusted).
    ProtectedPeerIp,
    /// Banning another peer would violate `ABSOLUTE_MIN_HEALTHY_PEERS`.
    MinHealthyPeersViolation,
    /// Concurrent AI peer ban cap (`ABSOLUTE_MAX_CONCURRENT_PEER_BANS`) reached.
    MaxPeerBansReached,
    /// Target string is missing or unparseable as an IP address.
    InvalidTarget,
}

/// Maps a forward defense action to its exact inverse rollback action.
#[must_use]
pub const fn inverse_action(action: OperationalAction) -> Option<OperationalAction> {
    match action {
        OperationalAction::QuarantinePeerIp => Some(OperationalAction::ReleasePeerIp),
        OperationalAction::TightenRpcShield => Some(OperationalAction::RelaxRpcShield),
        OperationalAction::RaiseMempoolFeeFloor => Some(OperationalAction::ResetMempoolFeeFloor),
        OperationalAction::BlacklistTransaction => Some(OperationalAction::UnblacklistTransaction),
        OperationalAction::ThrottleRpcClientIp => Some(OperationalAction::ReleaseRpcClientIp),
        OperationalAction::TightenRpcRateLimits => Some(OperationalAction::RelaxRpcRateLimits),
        OperationalAction::EnableMempoolAntiChurn => {
            Some(OperationalAction::DisableMempoolAntiChurn)
        }
        _ => None,
    }
}

/// Tracks active reversible defense leases, rate budgets, and cooldowns.
#[derive(Debug, Default)]
pub struct DefenseLeaseManager {
    leases: Vec<DefenseLease>,
    recent_grants_ms: VecDeque<u64>,
    cooldowns: HashMap<String, u64>,
    next_seq: u64,
}

impl DefenseLeaseManager {
    /// Creates an empty lease manager.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a snapshot of currently active leases.
    #[must_use]
    pub fn active_leases(&self) -> Vec<DefenseLease> {
        self.leases.clone()
    }

    /// Returns count of active peer IP quarantine leases.
    #[must_use]
    pub fn active_peer_ban_count(&self) -> usize {
        self.leases
            .iter()
            .filter(|l| l.action == OperationalAction::QuarantinePeerIp)
            .count()
    }

    /// Validates constitutional ceilings and registers a new reversible lease.
    #[allow(clippy::too_many_arguments)]
    pub fn try_grant(
        &mut self,
        action: OperationalAction,
        target: Option<String>,
        origin: DecisionOrigin,
        anomaly: AnomalyKind,
        evidence_ids: Vec<String>,
        requested_ttl_ms: u64,
        now_unix_ms: u64,
        pre_sli: NodeSliScore,
        connected_peers: u32,
        protected_peers: &[IpAddr],
    ) -> Result<DefenseLease, DefenseRejection> {
        if inverse_action(action).is_none() {
            return Err(DefenseRejection::UnsupportedAction);
        }

        // Enforce rolling 60s global action rate budget.
        let window_start = now_unix_ms.saturating_sub(60_000);
        while self
            .recent_grants_ms
            .front()
            .is_some_and(|&ts| ts < window_start)
        {
            self.recent_grants_ms.pop_front();
        }
        if self.recent_grants_ms.len() >= AiConstitution::ABSOLUTE_MAX_ACTIONS_PER_MINUTE {
            return Err(DefenseRejection::RateBudgetExhausted);
        }

        // Anti-eclipse and protected-peer checks for IP bans and RPC throttles.
        let canonical_target = if matches!(
            action,
            OperationalAction::QuarantinePeerIp | OperationalAction::ThrottleRpcClientIp
        ) {
            let Some(ip_str) = target.as_deref() else {
                return Err(DefenseRejection::InvalidTarget);
            };
            let ip: IpAddr = ip_str
                .parse()
                .map_err(|_| DefenseRejection::InvalidTarget)?;
            if AiConstitution::is_protected_ip(ip, protected_peers) {
                return Err(DefenseRejection::ProtectedPeerIp);
            }
            if action == OperationalAction::QuarantinePeerIp {
                if connected_peers <= AiConstitution::ABSOLUTE_MIN_HEALTHY_PEERS {
                    return Err(DefenseRejection::MinHealthyPeersViolation);
                }
                if self.active_peer_ban_count() >= AiConstitution::ABSOLUTE_MAX_CONCURRENT_PEER_BANS
                {
                    return Err(DefenseRejection::MaxPeerBansReached);
                }
            }
            Some(AiConstitution::normalize_ip(ip).to_string())
        } else {
            target
        };

        // Prune expired cooldown entries to bound memory under sustained DDoS.
        if self.cooldowns.len() > 256 {
            self.cooldowns.retain(|_, &mut until| until > now_unix_ms);
        }

        let key = Self::cooldown_key(action, canonical_target.as_deref());
        if self
            .cooldowns
            .get(&key)
            .is_some_and(|&until| now_unix_ms < until)
        {
            return Err(DefenseRejection::TargetOnCooldown);
        }

        let ttl_ms = AiConstitution::clamp_lease_ttl_ms(requested_ttl_ms);
        self.next_seq = self.next_seq.saturating_add(1);
        let lease = DefenseLease {
            lease_id: format!("lease-{}-{}", now_unix_ms, self.next_seq),
            action,
            target: canonical_target,
            origin,
            granted_at_unix_ms: now_unix_ms,
            expires_at_unix_ms: now_unix_ms.saturating_add(ttl_ms),
            pre_sli,
            evidence_ids,
            anomaly,
        };
        // Avoid duplicating an identical active non-IP shield lease.
        self.leases
            .retain(|l| !(l.action == lease.action && l.target == lease.target));
        self.leases.push(lease.clone());
        self.recent_grants_ms.push_back(now_unix_ms);
        self.cooldowns
            .insert(key, now_unix_ms.saturating_add(ttl_ms));
        Ok(lease)
    }

    fn cooldown_key(action: OperationalAction, target: Option<&str>) -> String {
        if let Some(raw) = target
            && let Ok(ip) = raw.parse::<IpAddr>()
        {
            return format!("{action:?}:{}", AiConstitution::normalize_ip(ip));
        }
        format!("{action:?}:{}", target.unwrap_or("*"))
    }

    /// Evaluates active leases for expiry, kill-switch revocation, or SLI regression.
    pub fn evaluate_leases(
        &mut self,
        now_unix_ms: u64,
        current_sli: NodeSliScore,
        kill_switch_active: bool,
    ) -> Vec<LeaseRollback> {
        let mut rollbacks = Vec::new();
        let mut keep = Vec::with_capacity(self.leases.len());
        for lease in self.leases.drain(..) {
            let reason = if kill_switch_active {
                Some(RollbackReason::KillSwitch)
            } else if now_unix_ms >= lease.expires_at_unix_ms {
                Some(RollbackReason::Expired)
            } else if now_unix_ms.saturating_sub(lease.granted_at_unix_ms)
                >= AiConstitution::MIN_ROLLBACK_OBSERVATION_MS
                && current_sli
                    .overall_bps
                    .saturating_add(AiConstitution::AUTO_ROLLBACK_SLI_DROP_BPS)
                    < lease.pre_sli.overall_bps
            {
                Some(RollbackReason::SliRegression)
            } else {
                None
            };
            if let Some(reason) = reason
                && let Some(rollback_action) = inverse_action(lease.action)
            {
                rollbacks.push(LeaseRollback {
                    lease,
                    rollback_action,
                    reason,
                });
            } else {
                keep.push(lease);
            }
        }
        self.leases = keep;
        self.cooldowns.retain(|_, &mut until| until > now_unix_ms);
        rollbacks
    }

    /// Manually revokes an active lease without refunding its rate-budget slot
    /// or erasing its cooldown, preventing grant-then-revoke rate-limit bypasses.
    pub fn revoke_lease(&mut self, lease_id: &str) -> Option<DefenseLease> {
        let pos = self.leases.iter().position(|l| l.lease_id == lease_id)?;
        Some(self.leases.remove(pos))
    }

    /// Aborts a single lease whose host execution failed, restoring rate-budget
    /// and cooldown state without disturbing unrelated active leases.
    pub fn abort_grant(&mut self, lease_id: &str) -> Option<DefenseLease> {
        let pos = self.leases.iter().position(|l| l.lease_id == lease_id)?;
        let removed = self.leases.remove(pos);
        let key = Self::cooldown_key(removed.action, removed.target.as_deref());
        self.cooldowns.remove(&key);
        if let Some(ts_pos) = self
            .recent_grants_ms
            .iter()
            .rposition(|&ts| ts == removed.granted_at_unix_ms)
        {
            self.recent_grants_ms.remove(ts_pos);
        }
        Some(removed)
    }

    /// Immediately revokes every active lease (used by emergency kill switch).
    pub fn revoke_all(&mut self) -> Vec<LeaseRollback> {
        let mut rollbacks = Vec::new();
        for lease in self.leases.drain(..) {
            if let Some(rollback_action) = inverse_action(lease.action) {
                rollbacks.push(LeaseRollback {
                    lease,
                    rollback_action,
                    reason: RollbackReason::KillSwitch,
                });
            }
        }
        rollbacks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_manager_blocks_protected_ips_eclipse_and_rolls_back_on_regression() {
        let mut mgr = DefenseLeaseManager::new();
        let trusted: IpAddr = "198.51.100.10".parse().unwrap();
        let attacker = "93.184.216.34".to_string();
        let sli = NodeSliScore {
            overall_bps: 9_000,
            ..Default::default()
        };

        assert_eq!(
            mgr.try_grant(
                OperationalAction::QuarantinePeerIp,
                Some("198.51.100.10".to_string()),
                DecisionOrigin::DeterministicDetector,
                AnomalyKind::P2pPeerMisbehavior,
                vec!["ev-1".to_string()],
                30_000,
                1_000,
                sli,
                8,
                &[trusted],
            ),
            Err(DefenseRejection::ProtectedPeerIp)
        );
        assert_eq!(
            mgr.try_grant(
                OperationalAction::QuarantinePeerIp,
                Some(attacker.clone()),
                DecisionOrigin::DeterministicDetector,
                AnomalyKind::P2pPeerMisbehavior,
                vec!["ev-1".to_string()],
                30_000,
                1_000,
                sli,
                4,
                &[trusted],
            ),
            Err(DefenseRejection::MinHealthyPeersViolation)
        );

        let lease = mgr
            .try_grant(
                OperationalAction::QuarantinePeerIp,
                Some(attacker),
                DecisionOrigin::DeterministicDetector,
                AnomalyKind::P2pPeerMisbehavior,
                vec!["ev-1".to_string()],
                30_000,
                1_000,
                sli,
                8,
                &[trusted],
            )
            .expect("lease granted");
        assert_eq!(lease.expires_at_unix_ms, 31_000);

        // Before observation window ends, SLI drop does not trigger rollback.
        assert!(
            mgr.evaluate_leases(
                3_000,
                NodeSliScore {
                    overall_bps: 7_000,
                    ..Default::default()
                },
                false,
            )
            .is_empty()
        );

        // After observation window ends, SLI drop > 800bps triggers auto-rollback.
        let rolled = mgr.evaluate_leases(
            7_000,
            NodeSliScore {
                overall_bps: 7_500,
                ..Default::default()
            },
            false,
        );
        assert_eq!(rolled.len(), 1);
        assert_eq!(rolled[0].reason, RollbackReason::SliRegression);
        assert_eq!(rolled[0].rollback_action, OperationalAction::ReleasePeerIp);
    }
}
