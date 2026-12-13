//! Per-peer reputation score tracking.

use super::{PeerContribution, reputation};
use std::time::{Duration, Instant};

/// Peer reputation tracking for identifying misbehaving peers.
#[derive(Debug, Clone)]
pub struct PeerReputation {
    /// Current reputation score.
    pub score: i32,
    /// Number of violations recorded.
    pub violations: u32,
    /// Last time the peer was seen.
    pub last_seen: Option<Instant>,
    /// Last time a handshake completion credit was awarded.
    pub last_handshake_credit: Option<Instant>,
    /// Time when the peer was first seen.
    pub first_seen: Instant,
}

impl PeerReputation {
    /// Creates a new peer reputation with a neutral score.
    pub fn new() -> Self {
        Self {
            score: 0,
            violations: 0,
            last_seen: None,
            last_handshake_credit: None,
            first_seen: Instant::now(),
        }
    }

    /// Moves a score one point toward zero per [`reputation::DECAY_INTERVAL`] of
    /// idle time, so neither a fault nor a credit is remembered forever.
    fn decayed(score: i32, idle: Duration) -> i32 {
        let steps = i32::try_from(idle.as_secs() / reputation::DECAY_INTERVAL.as_secs())
            .unwrap_or(i32::MAX);
        if score < 0 {
            score.saturating_add(steps).min(0)
        } else {
            score.saturating_sub(steps).max(0)
        }
    }

    /// Adjusts the reputation score by the given delta, applying the decay
    /// accumulated since the last change.
    pub fn adjust_score(&mut self, delta: i32) {
        self.adjust_score_at(delta, Instant::now());
    }

    fn adjust_score_at(&mut self, delta: i32, now: Instant) {
        let idle = self
            .last_seen
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last));
        self.score = Self::decayed(self.score, idle);
        if delta >= 0 {
            // A long clean history must not let a peer absorb fault after fault.
            self.score = self.score.saturating_add(delta).min(reputation::MAX_SCORE);
        } else {
            self.score = self.score.saturating_add(delta);
            self.violations += 1;
        }
        self.last_seen = Some(now);
    }

    /// Records a positive contribution, gating repeated handshake credits by IP
    /// cooldown so reconnect cycling cannot erase prior fault penalties.
    pub fn record_contribution(&mut self, contribution: PeerContribution) {
        self.record_contribution_at(contribution, Instant::now());
    }

    fn record_contribution_at(&mut self, contribution: PeerContribution, now: Instant) {
        if contribution == PeerContribution::HandshakeSuccess {
            if let Some(last) = self.last_handshake_credit
                && now.saturating_duration_since(last) < reputation::HANDSHAKE_CREDIT_COOLDOWN
            {
                self.last_seen = Some(now);
                return;
            }
            self.last_handshake_credit = Some(now);
        }
        self.adjust_score_at(contribution.reward(), now);
    }

    /// Returns true if the peer's reputation has reached the threshold.
    ///
    /// Two protocol violations (-50 each) on a fresh score reach -100 exactly,
    /// so the comparison is inclusive.
    pub fn is_misbehaving(&self, threshold: i32) -> bool {
        self.score <= threshold
    }

    /// Returns true if this is a new peer with no history.
    pub fn is_new(&self) -> bool {
        self.last_seen.is_none()
    }
}

impl Default for PeerReputation {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod peer_reputation_tests {
    use super::{PeerReputation, reputation};
    use std::time::{Duration, Instant};

    fn reputation_seen_ago(score: i32, idle: Duration) -> PeerReputation {
        let now = Instant::now();
        PeerReputation {
            score,
            violations: u32::from(score < 0),
            last_seen: Some(now.checked_sub(idle).expect("test clock retains history")),
            last_handshake_credit: None,
            first_seen: now,
        }
    }

    #[test]
    fn negative_score_recovers_toward_zero_over_time() {
        let mut reputation = reputation_seen_ago(-50, reputation::DECAY_INTERVAL * 3);

        reputation.adjust_score(0);

        assert_eq!(reputation.score, -47);
        assert_eq!(reputation.violations, 1, "decay is not a new violation");
    }

    #[test]
    fn decay_never_crosses_zero() {
        let mut negative = reputation_seen_ago(-2, reputation::DECAY_INTERVAL * 100);
        let mut positive = reputation_seen_ago(5, reputation::DECAY_INTERVAL * 100);

        negative.adjust_score(0);
        positive.adjust_score(0);

        assert_eq!(negative.score, 0);
        assert_eq!(positive.score, 0);
    }

    #[test]
    fn decay_is_applied_before_the_new_delta() {
        // -40 decays to -39 over one interval, then the fault lands on top.
        let mut reputation = reputation_seen_ago(-40, reputation::DECAY_INTERVAL);

        reputation.adjust_score(-1);

        assert_eq!(reputation.score, -40);
    }

    #[test]
    fn positive_score_is_capped() {
        let mut reputation = PeerReputation::new();

        for _ in 0..20 {
            reputation.adjust_score(reputation::SUCCESSFUL_HANDSHAKE);
        }

        assert_eq!(reputation.score, reputation::MAX_SCORE);
    }
}
