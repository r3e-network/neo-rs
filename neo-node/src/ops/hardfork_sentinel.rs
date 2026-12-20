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
use neo_system::NeoSystem;
use neo_system::events::handlers::CommittedHandler;
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet};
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
    fn needs_runtime_block_cache_on_commit(&self) -> bool {
        false
    }

    fn blockchain_committed_handler(&self, _sender: Option<&NeoSystem>, block: &Block) {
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

/// Alert state emitted by [`OnChainHardforkMonitor::evaluate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SentinelStatus {
    /// No scheduled unsupported hardfork threatens the current height.
    Clear,
    /// A known supported hardfork is scheduled ahead of `tip_height`.
    UpcomingSupported {
        /// Hardfork name (e.g., `HF_Iara`).
        name: String,
        /// Scheduled activation block height.
        activation_height: u32,
        /// Remaining blocks until activation.
        blocks_remaining: u32,
    },
    /// An unsupported hardfork is scheduled; operator must upgrade before countdown hits 0.
    UnsupportedCountdown {
        /// Unsupported hardfork name.
        name: String,
        /// Scheduled activation block height.
        activation_height: u32,
        /// Remaining blocks before safe read-only pause engages.
        blocks_remaining: u32,
    },
    /// Unsupported hardfork height reached (or imminent): pause execution read-only!
    UnsupportedReachedPause {
        /// Unsupported hardfork name.
        name: String,
        /// Scheduled activation block height.
        activation_height: u32,
    },
}

/// One-shot startup monitor comparing on-chain `Policy.activateHardfork` entries
/// (including unknown future hardfork names) against binary capabilities.
#[derive(Debug, Clone)]
pub(crate) struct OnChainHardforkMonitor {
    supported: BTreeSet<String>,
    scheduled: BTreeMap<String, u32>,
}

impl OnChainHardforkMonitor {
    /// Creates a monitor recognizing the given exact hardfork names.
    #[must_use]
    pub(crate) fn new(supported: impl IntoIterator<Item = String>) -> Self {
        Self {
            supported: supported.into_iter().collect(),
            scheduled: BTreeMap::new(),
        }
    }

    /// Records a `HardforkActivationScheduled(name, height)` entry.
    pub(crate) fn observe_scheduled(&mut self, name: impl Into<String>, activation_height: u32) {
        self.scheduled.insert(name.into(), activation_height);
    }

    /// Evaluates the highest-severity status at `tip_height`.
    #[must_use]
    pub(crate) fn evaluate(&self, tip_height: u32) -> SentinelStatus {
        let mut best_unsupported: Option<(&str, u32)> = None;
        let mut best_supported: Option<(&str, u32)> = None;
        for (name, &height) in &self.scheduled {
            if self.supported.contains(name) {
                if height > tip_height && best_supported.is_none_or(|(_, cur)| height < cur) {
                    best_supported = Some((name.as_str(), height));
                }
            } else if best_unsupported.is_none_or(|(_, cur)| height < cur) {
                best_unsupported = Some((name.as_str(), height));
            }
        }
        if let Some((name, activation_height)) = best_unsupported {
            if tip_height >= activation_height {
                return SentinelStatus::UnsupportedReachedPause {
                    name: name.to_string(),
                    activation_height,
                };
            }
            return SentinelStatus::UnsupportedCountdown {
                name: name.to_string(),
                activation_height,
                blocks_remaining: activation_height.saturating_sub(tip_height),
            };
        }
        if let Some((name, activation_height)) = best_supported {
            return SentinelStatus::UpcomingSupported {
                name: name.to_string(),
                activation_height,
                blocks_remaining: activation_height.saturating_sub(tip_height),
            };
        }
        SentinelStatus::Clear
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

    #[test]
    fn onchain_monitor_escalates_countdown_and_pauses_before_unsupported_hardfork() {
        let mut monitor = OnChainHardforkMonitor::new(["HF_Huyao".to_string()]);
        assert_eq!(monitor.evaluate(100), SentinelStatus::Clear);

        monitor.observe_scheduled("HF_Huyao", 150);
        assert_eq!(
            monitor.evaluate(100),
            SentinelStatus::UpcomingSupported {
                name: "HF_Huyao".to_string(),
                activation_height: 150,
                blocks_remaining: 50,
            }
        );

        monitor.observe_scheduled("HF_Iara", 200);
        assert_eq!(
            monitor.evaluate(120),
            SentinelStatus::UnsupportedCountdown {
                name: "HF_Iara".to_string(),
                activation_height: 200,
                blocks_remaining: 80,
            }
        );
        assert_eq!(
            monitor.evaluate(200),
            SentinelStatus::UnsupportedReachedPause {
                name: "HF_Iara".to_string(),
                activation_height: 200,
            }
        );
    }
}
