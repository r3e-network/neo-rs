//! On-chain dynamic hardfork countdown and activation sentinel.
//!
//! Observes committed block heights against the active [`ProtocolSettings`]
//! hardfork schedule and emits deduplicated operator warnings as each upcoming
//! hardfork crosses configurable countdown bands (`10_000`, `1_000`, `100`,
//! `10`, and `0` blocks remaining).
#![forbid(unsafe_code)]

use neo_primitives::Hardfork;
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Block;
use neo_system::i_event_handlers::CommittedHandler;
use parking_lot::Mutex;
use std::any::Any;
use std::collections::BTreeMap;
use tracing::{info, warn};

/// Default countdown bands (blocks remaining until activation) that trigger one alert each.
pub(crate) const DEFAULT_COUNTDOWN_THRESHOLDS: [u32; 5] = [10_000, 1_000, 100, 10, 0];

/// Structured alert emitted when a hardfork enters a countdown band or activates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HardforkAlert {
    /// Hardfork crossing the threshold.
    pub(crate) hardfork: Hardfork,
    /// Scheduled activation block height.
    pub(crate) activation_height: u32,
    /// Current committed block height.
    pub(crate) current_height: u32,
    /// Remaining blocks (`0` at or after activation).
    pub(crate) blocks_remaining: u32,
    /// Lowest countdown threshold satisfied by this alert.
    pub(crate) threshold: u32,
}

/// Thread-safe sentinel deduplicating countdown alerts per [`Hardfork`].
#[derive(Debug)]
pub(crate) struct HardforkSentinel {
    schedule: Vec<(Hardfork, u32)>,
    thresholds: Vec<u32>,
    last_alerted_threshold: Mutex<BTreeMap<Hardfork, u32>>,
}

impl HardforkSentinel {
    /// Builds a sentinel from `settings.hardforks` with [`DEFAULT_COUNTDOWN_THRESHOLDS`].
    #[must_use]
    pub(crate) fn from_settings(settings: &ProtocolSettings) -> Self {
        let mut schedule: Vec<(Hardfork, u32)> = settings
            .hardforks
            .iter()
            .map(|(hf, height)| (*hf, *height))
            .collect();
        schedule.sort_by_key(|(hf, height)| (*height, *hf as u32));
        Self::new(schedule, DEFAULT_COUNTDOWN_THRESHOLDS.to_vec())
    }

    /// Builds a sentinel from an explicit `(hardfork, activation_height)` schedule.
    #[must_use]
    pub(crate) fn new(schedule: Vec<(Hardfork, u32)>, mut thresholds: Vec<u32>) -> Self {
        thresholds.sort_unstable_by(|a, b| b.cmp(a));
        thresholds.dedup();
        Self {
            schedule,
            thresholds,
            last_alerted_threshold: Mutex::new(BTreeMap::new()),
        }
    }

    /// Evaluates `current_height` against the schedule, returning newly crossed alerts once each.
    ///
    /// On the very first call (`last_alerted` empty), hardforks that activated strictly
    /// in the past (`current_height > activation_height`) are silently marked as already
    /// active (`threshold = 0`) so node startup at MainNet tip never emits historical spam.
    pub(crate) fn observe_height(&self, current_height: u32) -> Vec<HardforkAlert> {
        let mut alerts = Vec::new();
        let mut alerted = self.last_alerted_threshold.lock();
        for &(hardfork, activation_height) in &self.schedule {
            let remaining = activation_height.saturating_sub(current_height);
            let prev = alerted.get(&hardfork).copied();
            if prev.is_none() && current_height > activation_height {
                alerted.insert(hardfork, 0);
                continue;
            }
            let Some(&crossed) = self.thresholds.iter().rev().find(|&&t| remaining <= t) else {
                continue;
            };
            if prev.is_some_and(|p| p <= crossed) {
                continue;
            }
            alerted.insert(hardfork, crossed);
            alerts.push(HardforkAlert {
                hardfork,
                activation_height,
                current_height,
                blocks_remaining: remaining,
                threshold: crossed,
            });
        }
        alerts
    }
}

impl CommittedHandler for HardforkSentinel {
    fn blockchain_committed_handler(&self, _sender: &dyn Any, block: &Block) {
        for alert in self.observe_height(block.index()) {
            if alert.blocks_remaining == 0 {
                info!(
                    target: "neo::hardfork_sentinel",
                    hardfork = ?alert.hardfork,
                    activation_height = alert.activation_height,
                    current_height = alert.current_height,
                    "hardfork activated"
                );
            } else {
                warn!(
                    target: "neo::hardfork_sentinel",
                    hardfork = ?alert.hardfork,
                    activation_height = alert.activation_height,
                    current_height = alert.current_height,
                    blocks_remaining = alert.blocks_remaining,
                    threshold = alert.threshold,
                    "upcoming hardfork activation countdown — ensure node software is upgraded"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardfork_sentinel_skips_historical_and_alerts_once_per_threshold() {
        let sentinel = HardforkSentinel::new(
            vec![(Hardfork::HfFaun, 1_000), (Hardfork::HfHuyao, 20_000)],
            vec![10_000, 1_000, 100, 10, 0],
        );

        // Starting at height 5_000 skips already-active HfFaun silently and does not alert HfHuyao yet.
        assert!(sentinel.observe_height(5_000).is_empty());
        // Crossing 10_000 blocks remaining fires exactly once.
        let a1 = sentinel.observe_height(10_000);
        assert_eq!(a1.len(), 1);
        assert_eq!(a1[0].hardfork, Hardfork::HfHuyao);
        assert_eq!(a1[0].threshold, 10_000);
        assert!(sentinel.observe_height(10_500).is_empty());
        // Jumping directly past 1_000 and 100 emits only the tightest newly crossed band (10).
        let a2 = sentinel.observe_height(19_995);
        assert_eq!(a2.len(), 1);
        assert_eq!(a2[0].threshold, 10);
        assert_eq!(a2[0].blocks_remaining, 5);
        // Activation height fires `0` exactly once.
        let a3 = sentinel.observe_height(20_000);
        assert_eq!(a3.len(), 1);
        assert_eq!(a3[0].threshold, 0);
        assert_eq!(a3[0].blocks_remaining, 0);
        assert!(sentinel.observe_height(20_001).is_empty());
    }

    #[test]
    fn hardfork_sentinel_loads_mainnet_schedule() {
        let sentinel = HardforkSentinel::from_settings(&ProtocolSettings::mainnet());
        assert!(
            sentinel
                .schedule
                .iter()
                .any(|(hf, h)| *hf == Hardfork::HfHuyao && *h == 15_990_000)
        );
    }
}
