use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Deterministic stall severity levels ordered by non-progress duration thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StallLevel {
    /// Initial stall tier triggering non-intrusive diagnostics and alerts.
    Level1,
    /// Intermediate stall tier allowing validator review recommendations.
    Level2,
    /// Severe stall tier allowing safe maintenance recommendations.
    Level3,
}

/// Reasons a [`StallDetector`] could not classify chain health deterministically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownReason {
    /// Network height was not supplied in the observation.
    MissingNetworkHeight,
    /// Connected peers were reported, but maximum peer height was missing.
    MissingPeerHeight,
    /// Observation timestamp preceded the last recorded progress timestamp.
    ClockRegression,
    /// Supplied network height disagreed with `max(local_height, max_peer_height)`.
    InconsistentHeights,
    /// Expected validator count was zero.
    MissingValidatorSet,
    /// Active validator count exceeded the expected validator set size.
    InconsistentValidatorSet,
    /// Stall duration threshold elapsed with zero connected peers.
    NoConnectivity,
}

/// Deterministic consensus liveness classification produced by [`StallDetector`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DetectionResult {
    /// Local chain progress is within configured stall thresholds.
    Healthy {
        /// Local block height at observation time.
        local_height: u32,
        /// Observed network height.
        network_height: u32,
    },
    /// Local chain progress stopped past a configured stall threshold with peer connectivity.
    Stalled {
        /// Highest crossed stall severity level.
        level: StallLevel,
        /// Local block height at observation time.
        local_height: u32,
        /// Observed network height.
        network_height: u32,
        /// Elapsed milliseconds since the last local block height advance.
        no_progress_ms: u64,
    },
    /// Required observation inputs were missing, inconsistent, or lacked connectivity.
    Unknown {
        /// Specific reason deterministic classification could not conclude healthy or stalled.
        reason: UnknownReason,
    },
}

impl DetectionResult {
    /// Returns the detected [`StallLevel`] when the result is [`DetectionResult::Stalled`].
    #[must_use]
    pub const fn stall_level(&self) -> Option<StallLevel> {
        match self {
            Self::Stalled { level, .. } => Some(*level),
            Self::Healthy { .. } | Self::Unknown { .. } => None,
        }
    }
}

/// Point-in-time consensus, height, peer, and validator metrics fed to [`StallDetector`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ConsensusObservation {
    /// Local node block height.
    pub local_height: u32,
    /// Aggregate network height derived from local and peer state.
    pub network_height: Option<u32>,
    /// Maximum block height advertised by connected peers.
    pub max_peer_height: Option<u32>,
    /// Unix timestamp in milliseconds of the last local block progress.
    pub last_progress_unix_ms: u64,
    /// Unix timestamp in milliseconds when this observation was captured.
    pub observed_at_unix_ms: u64,
    /// Current consensus view number.
    pub view_number: u32,
    /// Number of currently connected network peers.
    pub connected_peers: u32,
    /// Number of active validators participating in consensus.
    pub active_validators: u16,
    /// Total expected consensus validator count.
    pub expected_validators: u16,
}

/// Strictly increasing non-progress duration thresholds defining [`StallLevel`] tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StallPolicy {
    /// Non-progress threshold in milliseconds for [`StallLevel::Level1`].
    pub level1_after_ms: u64,
    /// Non-progress threshold in milliseconds for [`StallLevel::Level2`].
    pub level2_after_ms: u64,
    /// Non-progress threshold in milliseconds for [`StallLevel::Level3`].
    pub level3_after_ms: u64,
}

impl Default for StallPolicy {
    fn default() -> Self {
        Self {
            level1_after_ms: 30_000,
            level2_after_ms: 90_000,
            level3_after_ms: 300_000,
        }
    }
}

/// Pure deterministic consensus stall classifier driven by a validated [`StallPolicy`].
#[derive(Debug, Clone)]
pub struct StallDetector {
    policy: StallPolicy,
}

impl StallDetector {
    /// Validates `policy` thresholds and constructs a [`StallDetector`].
    pub fn new(policy: StallPolicy) -> Result<Self, StallPolicyError> {
        if policy.level1_after_ms == 0
            || policy.level1_after_ms >= policy.level2_after_ms
            || policy.level2_after_ms >= policy.level3_after_ms
        {
            return Err(StallPolicyError::InvalidThresholds);
        }
        Ok(Self { policy })
    }

    /// Deterministically classifies `observation` into healthy, stalled, or unknown state.
    #[must_use]
    pub fn detect(&self, observation: &ConsensusObservation) -> DetectionResult {
        let Some(network_height) = observation.network_height else {
            return DetectionResult::Unknown {
                reason: UnknownReason::MissingNetworkHeight,
            };
        };
        if observation.observed_at_unix_ms < observation.last_progress_unix_ms {
            return DetectionResult::Unknown {
                reason: UnknownReason::ClockRegression,
            };
        }
        if observation.connected_peers > 0 && observation.max_peer_height.is_none() {
            return DetectionResult::Unknown {
                reason: UnknownReason::MissingPeerHeight,
            };
        }
        let observed_network_height = observation
            .max_peer_height
            .map_or(observation.local_height, |height| {
                observation.local_height.max(height)
            });
        if network_height != observed_network_height {
            return DetectionResult::Unknown {
                reason: UnknownReason::InconsistentHeights,
            };
        }
        if observation.expected_validators == 0 {
            return DetectionResult::Unknown {
                reason: UnknownReason::MissingValidatorSet,
            };
        }
        if observation.active_validators > observation.expected_validators {
            return DetectionResult::Unknown {
                reason: UnknownReason::InconsistentValidatorSet,
            };
        }
        let no_progress_ms = observation
            .observed_at_unix_ms
            .saturating_sub(observation.last_progress_unix_ms);
        let level = if no_progress_ms >= self.policy.level3_after_ms {
            Some(StallLevel::Level3)
        } else if no_progress_ms >= self.policy.level2_after_ms {
            Some(StallLevel::Level2)
        } else if no_progress_ms >= self.policy.level1_after_ms {
            Some(StallLevel::Level1)
        } else {
            None
        };

        match level {
            Some(_) if observation.connected_peers == 0 => DetectionResult::Unknown {
                reason: UnknownReason::NoConnectivity,
            },
            Some(level) => DetectionResult::Stalled {
                level,
                local_height: observation.local_height,
                network_height,
                no_progress_ms,
            },
            None => DetectionResult::Healthy {
                local_height: observation.local_height,
                network_height,
            },
        }
    }
}

/// Errors returned when constructing a [`StallDetector`] from a [`StallPolicy`].
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StallPolicyError {
    /// Policy thresholds were zero or not strictly increasing across levels.
    #[error("stall thresholds must be non-zero and strictly increasing")]
    InvalidThresholds,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation(no_progress_ms: u64) -> ConsensusObservation {
        ConsensusObservation {
            local_height: 10,
            network_height: Some(11),
            max_peer_height: Some(11),
            last_progress_unix_ms: 1_000,
            observed_at_unix_ms: 1_000 + no_progress_ms,
            view_number: 2,
            connected_peers: 3,
            active_validators: 7,
            expected_validators: 7,
        }
    }

    #[test]
    fn classifies_all_three_levels_deterministically() {
        let detector = StallDetector::new(StallPolicy::default()).unwrap();
        assert_eq!(
            detector.detect(&observation(30_000)).stall_level(),
            Some(StallLevel::Level1)
        );
        assert_eq!(
            detector.detect(&observation(90_000)).stall_level(),
            Some(StallLevel::Level2)
        );
        assert_eq!(
            detector.detect(&observation(300_000)).stall_level(),
            Some(StallLevel::Level3)
        );
    }

    #[test]
    fn equal_height_with_sustained_no_progress_is_stalled() {
        let detector = StallDetector::new(StallPolicy::default()).unwrap();
        let mut value = observation(90_000);
        value.network_height = Some(value.local_height);
        value.max_peer_height = Some(value.local_height);
        assert_eq!(
            detector.detect(&value),
            DetectionResult::Stalled {
                level: StallLevel::Level2,
                local_height: 10,
                network_height: 10,
                no_progress_ms: 90_000,
            }
        );
    }

    #[test]
    fn equal_height_without_peer_evidence_is_unknown_after_threshold() {
        let detector = StallDetector::new(StallPolicy::default()).unwrap();
        let mut value = observation(30_000);
        value.network_height = Some(value.local_height);
        value.max_peer_height = None;
        value.connected_peers = 0;
        assert_eq!(
            detector.detect(&value),
            DetectionResult::Unknown {
                reason: UnknownReason::NoConnectivity
            }
        );
    }

    #[test]
    fn returns_unknown_when_required_observation_is_missing() {
        let detector = StallDetector::new(StallPolicy::default()).unwrap();
        let mut value = observation(300_000);
        value.network_height = None;
        assert_eq!(
            detector.detect(&value),
            DetectionResult::Unknown {
                reason: UnknownReason::MissingNetworkHeight
            }
        );
    }
}
