//! On-chain dynamic hardfork sentinel (`Policy.activateHardfork` monitor).
//!
//! Tracks `HardforkActivationScheduled` events emitted by `PolicyContract` and
//! fails closed before the node blindly executes blocks past an activation
//! height for a hardfork this binary does not implement.

use std::collections::{BTreeMap, BTreeSet};

/// Alert state emitted by [`HardforkSentinel::evaluate`].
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

/// Monitors dynamically scheduled hardforks against binary capabilities.
#[derive(Debug, Clone)]
pub(crate) struct HardforkSentinel {
    supported: BTreeSet<String>,
    scheduled: BTreeMap<String, u32>,
}

impl HardforkSentinel {
    /// Creates a sentinel recognizing the given exact hardfork names.
    #[must_use]
    pub(crate) fn new(supported: impl IntoIterator<Item = String>) -> Self {
        Self {
            supported: supported.into_iter().collect(),
            scheduled: BTreeMap::new(),
        }
    }

    /// Records a `HardforkActivationScheduled(name, height)` event.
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
    fn sentinel_escalates_countdown_and_pauses_before_unsupported_hardfork() {
        let mut sentinel = HardforkSentinel::new(["HF_Huyao".to_string()]);
        assert_eq!(sentinel.evaluate(100), SentinelStatus::Clear);

        sentinel.observe_scheduled("HF_Huyao", 150);
        assert_eq!(
            sentinel.evaluate(100),
            SentinelStatus::UpcomingSupported {
                name: "HF_Huyao".to_string(),
                activation_height: 150,
                blocks_remaining: 50,
            }
        );

        sentinel.observe_scheduled("HF_Iara", 200);
        assert_eq!(
            sentinel.evaluate(120),
            SentinelStatus::UnsupportedCountdown {
                name: "HF_Iara".to_string(),
                activation_height: 200,
                blocks_remaining: 80,
            }
        );
        assert_eq!(
            sentinel.evaluate(200),
            SentinelStatus::UnsupportedReachedPause {
                name: "HF_Iara".to_string(),
                activation_height: 200,
            }
        );
    }
}
