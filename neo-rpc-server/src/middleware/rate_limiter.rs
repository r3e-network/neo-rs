//! Per-IP and per-method rate limiting using `governor`.
//!
//! Concurrent implementation using `governor`'s keyed GCRA limiter for each
//! method-cost tier.
//! Supports different rate limits for different RPC methods based on computational cost.

use dashmap::DashMap;
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};
use std::{
    collections::HashMap,
    net::IpAddr,
    num::NonZeroU32,
    time::{Duration, Instant},
};

/// Result of a rate limit check
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitCheckResult {
    /// Request is allowed
    Allowed,
    /// Request is blocked due to rate limiting
    Blocked,
    /// Rate limiting is disabled
    Disabled,
}

impl RateLimitCheckResult {
    /// Returns `true` if the request is allowed
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed | Self::Disabled)
    }

    /// Returns `true` if the request is blocked
    #[must_use]
    pub const fn is_blocked(&self) -> bool {
        matches!(self, Self::Blocked)
    }
}

/// Rate limit tier for different method categories
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RateLimitTier {
    /// Cheap read-only operations (getblockcount, getversion, etc.)
    Cheap,
    /// Standard operations (getblock, gettransaction, etc.)
    Standard,
    /// Expensive operations (invokefunction, invokescript, findstorage, etc.)
    Expensive,
    /// Write operations (sendrawtransaction)
    Write,
}

impl RateLimitTier {
    /// Get the rate limit tier for a given RPC method
    #[must_use]
    pub fn from_method(method: &str) -> Self {
        let method_lower = method.to_ascii_lowercase();
        match method_lower.as_str() {
            // Cheap operations - simple state lookups
            "getblockcount" | "getconnectioncount" | "getrawmempool" | "getversion"
            | "getcommittee" | "getvalidators" | "ping" => Self::Cheap,

            // Expensive operations - VM execution, complex queries
            "invokefunction"
            | "invokescript"
            | "invokecontractverify"
            | "findstorage"
            | "findstates"
            | "getproof"
            | "traverseiterator"
            | "terminatesession"
            | "getunclaimedgas"
            | "calculatenetworkfee"
            | "getwalletunclaimedgas" => Self::Expensive,

            // Write operations
            "sendrawtransaction" | "submitblock" | "sendrawtransactionencrypted" => Self::Write,

            // Standard operations - everything else
            _ => Self::Standard,
        }
    }

    /// Get the default rate limit configuration for this tier
    #[must_use]
    pub const fn default_config(&self) -> RateLimitConfig {
        match self {
            Self::Cheap => RateLimitConfig {
                max_rps: 200,
                burst: 400,
            },
            Self::Standard => RateLimitConfig {
                max_rps: 100,
                burst: 200,
            },
            Self::Expensive => RateLimitConfig {
                max_rps: 20,
                burst: 40,
            },
            Self::Write => RateLimitConfig {
                max_rps: 10,
                burst: 20,
            },
        }
    }
}

const RATE_LIMIT_TIERS: [RateLimitTier; 4] = [
    RateLimitTier::Cheap,
    RateLimitTier::Standard,
    RateLimitTier::Expensive,
    RateLimitTier::Write,
];

/// Configuration for rate limiting
#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    /// Maximum requests per second per IP
    pub max_rps: u32,
    /// Burst capacity (requests allowed in a short burst)
    pub burst: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            max_rps: 100,
            burst: 200,
        }
    }
}

struct TierLimiter {
    limiter: DefaultKeyedRateLimiter<IpAddr>,
}

fn quota_from_config(config: &RateLimitConfig) -> Quota {
    let max_rps =
        NonZeroU32::new(config.max_rps).expect("rate limiter quota requires a positive max_rps");
    let burst =
        NonZeroU32::new(config.burst).expect("rate limiter quota requires a positive burst");
    Quota::per_second(max_rps).allow_burst(burst)
}

fn build_tier_limiters(
    default_config: &RateLimitConfig,
    tier_configs: &HashMap<RateLimitTier, RateLimitConfig>,
) -> HashMap<RateLimitTier, TierLimiter> {
    RATE_LIMIT_TIERS
        .into_iter()
        .filter_map(|tier| {
            let config = resolved_tier_config(default_config, tier_configs, tier);
            if config.max_rps == 0 || config.burst == 0 {
                return None;
            }

            Some((
                tier,
                TierLimiter {
                    limiter: RateLimiter::keyed(quota_from_config(&config)),
                },
            ))
        })
        .collect()
}

fn scale_down(value: u32, divisor: u32) -> u32 {
    value / divisor
}

fn resolved_tier_config(
    default_config: &RateLimitConfig,
    tier_configs: &HashMap<RateLimitTier, RateLimitConfig>,
    tier: RateLimitTier,
) -> RateLimitConfig {
    tier_configs
        .get(&tier)
        .cloned()
        .unwrap_or_else(|| match tier {
            RateLimitTier::Cheap => RateLimitConfig {
                max_rps: default_config.max_rps.saturating_mul(2),
                burst: default_config.burst.saturating_mul(2),
            },
            RateLimitTier::Standard => default_config.clone(),
            RateLimitTier::Expensive => RateLimitConfig {
                max_rps: scale_down(default_config.max_rps, 5),
                burst: scale_down(default_config.burst, 5),
            },
            RateLimitTier::Write => RateLimitConfig {
                max_rps: scale_down(default_config.max_rps, 10),
                burst: scale_down(default_config.burst, 10),
            },
        })
}

/// When the housekeeping passes of [`GovernorRateLimiter`] last ran. One lock
/// covers both, so two threads never sweep at the same time.
#[derive(Default)]
struct Housekeeping {
    /// When addresses unused for ten minutes were last dropped.
    stale_sweep: Option<Instant>,
    /// When the addresses used least recently were last dropped.
    eviction: Option<Instant>,
}

/// Concurrent per-IP rate limiter using keyed `governor` limiters.
///
/// Uses `governor`'s GCRA rate limiter with automatic cleanup of stale entries.
/// Supports per-method rate limiting with different tiers.
pub struct GovernorRateLimiter {
    tier_configs: HashMap<RateLimitTier, RateLimitConfig>,
    tier_limiters: HashMap<RateLimitTier, TierLimiter>,
    last_access: DashMap<IpAddr, Instant>,
    housekeeping: parking_lot::Mutex<Housekeeping>,
    /// Whether rate limiting is enabled
    enabled: bool,
}

impl GovernorRateLimiter {
    /// Create a new rate limiter with the given configuration
    ///
    /// The caller's config IS the Standard tier; the other tiers keep the
    /// preset ratios relative to it (Cheap ×2, Expensive ÷5, Write ÷10).
    /// R19: the previous implementation ignored the caller's `burst` and
    /// rescaled the presets by `max_rps/100`, so `max_rps=100, burst=1`
    /// silently produced a Standard burst of 200.
    #[must_use]
    pub fn new(config: RateLimitConfig) -> Self {
        // No per-tier overrides: every tier resolves from the preset ratios
        // relative to the caller's config, the Standard tier.
        let overrides = HashMap::new();
        let tier_configs = RATE_LIMIT_TIERS
            .into_iter()
            .map(|tier| (tier, resolved_tier_config(&config, &overrides, tier)))
            .collect();
        Self::build(config, tier_configs)
    }

    /// Create a new rate limiter with per-tier configurations
    #[must_use]
    pub fn with_tier_configs(
        default_config: RateLimitConfig,
        tier_configs: HashMap<RateLimitTier, RateLimitConfig>,
    ) -> Self {
        Self::build(default_config, tier_configs)
    }

    /// Shared constructor: `default_config` is the Standard tier and fills
    /// in any tier the given map does not override.
    fn build(
        default_config: RateLimitConfig,
        tier_configs: HashMap<RateLimitTier, RateLimitConfig>,
    ) -> Self {
        let tier_limiters = build_tier_limiters(&default_config, &tier_configs);
        let enabled = default_config.max_rps > 0 && default_config.burst > 0;
        Self {
            tier_configs,
            tier_limiters,
            last_access: DashMap::new(),
            housekeeping: parking_lot::Mutex::new(Housekeeping::default()),
            enabled,
        }
    }

    /// Check if a request from the given IP should be allowed
    ///
    /// Returns `RateLimitCheckResult::Allowed` if the request is allowed,
    /// `RateLimitCheckResult::Blocked` if rate limited.
    #[must_use]
    pub fn check(&self, ip: IpAddr) -> RateLimitCheckResult {
        self.check_with_tier(ip, RateLimitTier::Standard)
    }

    /// Check if a request from the given IP should be allowed for a specific method
    ///
    /// Returns `RateLimitCheckResult::Allowed` if the request is allowed,
    /// `RateLimitCheckResult::Blocked` if rate limited.
    #[must_use]
    pub fn check_for_method(&self, ip: IpAddr, method: &str) -> RateLimitCheckResult {
        let tier = RateLimitTier::from_method(method);
        self.check_with_tier(ip, tier)
    }

    /// Check if a request from the given IP should be allowed for a specific tier
    ///
    /// Returns `RateLimitCheckResult::Allowed` if the request is allowed,
    /// `RateLimitCheckResult::Blocked` if rate limited.
    #[must_use]
    pub fn check_with_tier(&self, ip: IpAddr, tier: RateLimitTier) -> RateLimitCheckResult {
        // Return early if rate limiting is disabled
        if !self.enabled {
            return RateLimitCheckResult::Disabled;
        }

        // Keep the address tables within bounds.
        self.run_housekeeping();

        let Some(tier_limiter) = self.tier_limiters.get(&tier) else {
            return RateLimitCheckResult::Blocked;
        };

        self.last_access.insert(ip, Instant::now());
        if tier_limiter.limiter.check_key(&ip).is_ok() {
            RateLimitCheckResult::Allowed
        } else {
            RateLimitCheckResult::Blocked
        }
    }

    /// Check rate limit and return a result that must be used
    ///
    /// This version ensures the caller cannot accidentally ignore the result.
    #[must_use]
    pub fn check_required(&self, ip: IpAddr, method: Option<&str>) -> RateLimitCheckResult {
        match method {
            Some(m) => self.check_for_method(ip, m),
            None => self.check(ip),
        }
    }

    /// Drops addresses nobody used for ten minutes, and, when a client keeps
    /// arriving from new addresses faster than that, the ones used least
    /// recently. Nothing runs while few addresses are tracked, and each pass
    /// runs on one thread at a time.
    fn run_housekeeping(&self) {
        const STALE_AFTER: Duration = Duration::from_secs(10 * 60);
        const CLEANUP_INTERVAL: Duration = Duration::from_secs(60);
        /// Up to this many addresses are all kept, however long they were unused.
        const MAX_ENTRIES: usize = 4096;
        /// What the stale sweep may leave: above it the least recently used
        /// addresses go, so the memory a flood of addresses can hold is capped.
        const HARD_CAP: usize = 4 * MAX_ENTRIES;
        /// The least often the overflow of `HARD_CAP` is trimmed. Between two
        /// trims the count can grow past the cap by what one second brings.
        const EVICTION_INTERVAL: Duration = Duration::from_secs(1);

        if self.last_access.len() <= MAX_ENTRIES {
            return;
        }

        let now = Instant::now();
        let Some(mut housekeeping) = self.housekeeping.try_lock() else {
            return;
        };
        let sweep = housekeeping
            .stale_sweep
            .is_none_or(|at| now.duration_since(at) >= CLEANUP_INTERVAL);
        let evict = self.last_access.len() > HARD_CAP
            && housekeeping
                .eviction
                .is_none_or(|at| now.duration_since(at) >= EVICTION_INTERVAL);
        if !sweep && !evict {
            return;
        }
        if sweep {
            housekeeping.stale_sweep = Some(now);
        }
        if evict {
            housekeeping.eviction = Some(now);
        }
        drop(housekeeping);

        if sweep {
            self.last_access
                .retain(|_, last_access| now.duration_since(*last_access) < STALE_AFTER);
        }
        if evict {
            self.evict_least_recently_used(MAX_ENTRIES);
        }
        for tier_limiter in self.tier_limiters.values() {
            tier_limiter.limiter.retain_recent();
            if sweep {
                tier_limiter.limiter.shrink_to_fit();
            }
        }
    }

    /// Forgets the addresses that were used least recently until `keep` are
    /// left. Their buckets are not touched: one that refilled is the same as a
    /// fresh one, and one that did not keeps limiting its address.
    fn evict_least_recently_used(&self, keep: usize) {
        let mut by_age: Vec<(Instant, IpAddr)> = self
            .last_access
            .iter()
            .map(|entry| (*entry.value(), *entry.key()))
            .collect();
        let excess = by_age.len().saturating_sub(keep);
        if excess == 0 {
            return;
        }
        // Partitions so that the `excess` oldest come first.
        by_age.select_nth_unstable_by_key(excess - 1, |(at, _)| *at);
        for (at, ip) in &by_age[..excess] {
            // The address may have been used again since the table was read.
            let _ = self.last_access.remove_if(ip, |_, current| current == at);
        }
    }

    /// Get current number of tracked IPs
    #[must_use]
    pub fn tracked_ips(&self) -> usize {
        self.last_access.len()
    }

    /// Get the configuration for a specific tier
    #[must_use]
    pub fn tier_config(&self, tier: RateLimitTier) -> Option<RateLimitConfig> {
        self.tier_configs.get(&tier).cloned()
    }

    /// Returns true if rate limiting is enabled
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }
}

impl Default for GovernorRateLimiter {
    fn default() -> Self {
        Self::new(RateLimitConfig::default())
    }
}

/// Builder for creating a rate limiter with custom tier configurations
pub struct RateLimiterBuilder {
    default_config: RateLimitConfig,
    tier_configs: HashMap<RateLimitTier, RateLimitConfig>,
}

impl RateLimiterBuilder {
    /// Create a new builder with the given default configuration
    #[must_use]
    pub fn new(default_config: RateLimitConfig) -> Self {
        Self {
            default_config,
            tier_configs: HashMap::new(),
        }
    }

    /// Set the configuration for a specific tier
    #[must_use]
    pub fn with_tier_config(mut self, tier: RateLimitTier, config: RateLimitConfig) -> Self {
        self.tier_configs.insert(tier, config);
        self
    }

    /// Build the rate limiter
    #[must_use]
    pub fn build(self) -> GovernorRateLimiter {
        GovernorRateLimiter::with_tier_configs(self.default_config, self.tier_configs)
    }
}

impl Default for RateLimiterBuilder {
    fn default() -> Self {
        Self::new(RateLimitConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rate_limiter_allows_requests_within_limit() {
        let config = RateLimitConfig {
            max_rps: 10,
            burst: 10,
        };
        let limiter = GovernorRateLimiter::new(config);
        let ip: IpAddr = "127.0.0.1".parse().unwrap();

        // Should allow burst requests
        for _ in 0..10 {
            assert!(limiter.check(ip).is_allowed());
        }
    }

    #[test]
    fn test_rate_limiter_blocks_after_burst() {
        // Use a very low rate to ensure blocking happens quickly
        let config = RateLimitConfig {
            max_rps: 1,
            burst: 2,
        };
        let limiter = GovernorRateLimiter::new(config);
        let ip: IpAddr = "127.0.0.1".parse().unwrap();

        // First two requests should be allowed (burst=2)
        assert!(limiter.check(ip).is_allowed());
        assert!(limiter.check(ip).is_allowed());

        // Third request should be blocked (burst exhausted, rate is 1/sec)
        let result = limiter.check(ip);
        assert!(
            result.is_blocked(),
            "Expected blocked after burst exhausted, got {result:?}"
        );
    }

    #[test]
    fn test_rate_limiter_disabled_when_zero() {
        let config = RateLimitConfig {
            max_rps: 0,
            burst: 0,
        };
        let limiter = GovernorRateLimiter::new(config);
        let ip: IpAddr = "127.0.0.1".parse().unwrap();

        // Should always allow when disabled
        for _ in 0..1000 {
            assert!(limiter.check(ip).is_allowed());
        }
        assert_eq!(limiter.check(ip), RateLimitCheckResult::Disabled);
    }

    #[test]
    fn test_disabled_limiter_does_not_track_ips() {
        let limiter = GovernorRateLimiter::new(RateLimitConfig {
            max_rps: 0,
            burst: 0,
        });
        let ip: IpAddr = "127.0.0.1".parse().unwrap();

        assert_eq!(limiter.check(ip), RateLimitCheckResult::Disabled);
        assert_eq!(limiter.tracked_ips(), 0);
    }

    #[test]
    fn test_rate_limiter_tracks_different_ips() {
        let config = RateLimitConfig {
            max_rps: 5,
            burst: 5,
        };
        let limiter = GovernorRateLimiter::new(config);
        let ip1: IpAddr = "127.0.0.1".parse().unwrap();
        let ip2: IpAddr = "192.168.1.1".parse().unwrap();

        // Exhaust ip1's burst
        for _ in 0..5 {
            let _ = limiter.check(ip1);
        }

        // ip2 should still have its full burst
        for _ in 0..5 {
            assert!(limiter.check(ip2).is_allowed());
        }
    }

    #[test]
    fn test_cleanup_removes_stale_tracked_ips_after_entry_limit() {
        let limiter = GovernorRateLimiter::new(RateLimitConfig {
            max_rps: 10,
            burst: 10,
        });
        let stale_at = Instant::now()
            .checked_sub(Duration::from_secs(11 * 60))
            .unwrap();
        for index in 0..=4096u32 {
            let ip = IpAddr::from([
                10,
                ((index >> 16) & 0xff) as u8,
                ((index >> 8) & 0xff) as u8,
                (index & 0xff) as u8,
            ]);
            limiter.last_access.insert(ip, stale_at);
        }

        let active_ip = IpAddr::from([192, 0, 2, 1]);
        assert_eq!(limiter.check(active_ip), RateLimitCheckResult::Allowed);

        assert_eq!(limiter.tracked_ips(), 1);
    }

    fn address(index: u32) -> IpAddr {
        IpAddr::from([
            10,
            ((index >> 16) & 0xff) as u8,
            ((index >> 8) & 0xff) as u8,
            (index & 0xff) as u8,
        ])
    }

    #[test]
    fn test_addresses_past_the_hard_cap_drop_the_least_recently_used() {
        // One token per second: a bucket that was used stays unrefilled.
        let limiter = GovernorRateLimiter::new(RateLimitConfig {
            max_rps: 1,
            burst: 2,
        });
        let limited = IpAddr::from([198, 51, 100, 1]);
        assert!(limiter.check(limited).is_allowed());
        assert!(limiter.check(limited).is_allowed());
        assert!(limiter.check(limited).is_blocked());

        // Four times the sweep threshold, none of them stale.
        let recently = Instant::now().checked_sub(Duration::from_secs(60)).unwrap();
        for index in 0..=16384u32 {
            limiter.last_access.insert(
                address(index),
                recently + Duration::from_millis(index.into()),
            );
        }
        limiter.last_access.insert(limited, recently);

        let newcomer = IpAddr::from([192, 0, 2, 1]);
        assert_eq!(limiter.check(newcomer), RateLimitCheckResult::Allowed);

        // The newcomer is tracked after the trim; the oldest addresses are not.
        assert_eq!(limiter.tracked_ips(), 4097);
        assert!(!limiter.last_access.contains_key(&limited));
        assert!(!limiter.last_access.contains_key(&address(0)));
        assert!(limiter.last_access.contains_key(&address(16384)));
        // Forgetting an address does not refill its bucket.
        assert!(limiter.check(limited).is_blocked());

        // The trim runs at most once a second, so more new addresses raise
        // the count past the cap until the next one.
        for index in 16385..=25000u32 {
            limiter
                .last_access
                .insert(address(index), Instant::now() + Duration::from_millis(10));
        }
        assert_eq!(limiter.check(newcomer), RateLimitCheckResult::Allowed);
        assert!(limiter.tracked_ips() > 4096 + 1);
    }

    #[test]
    fn test_per_method_rate_limiting_expensive() {
        let config = RateLimitConfig {
            max_rps: 100,
            burst: 100,
        };
        let limiter = GovernorRateLimiter::new(config.clone());
        let ip: IpAddr = "127.0.0.1".parse().unwrap();

        // Expensive method should have lower limits
        let expensive_config = limiter.tier_config(RateLimitTier::Expensive).unwrap();
        assert!(expensive_config.max_rps < config.max_rps);

        // Should be able to make fewer expensive requests than standard
        let mut allowed_expensive = 0;
        for _ in 0..100 {
            if limiter.check_for_method(ip, "invokefunction").is_allowed() {
                allowed_expensive += 1;
            } else {
                break;
            }
        }
        assert!(allowed_expensive < 100);
    }

    #[test]
    fn test_per_method_rate_limiting_cheap() {
        let config = RateLimitConfig {
            max_rps: 50,
            burst: 50,
        };
        let limiter = GovernorRateLimiter::new(config.clone());
        let _ip: IpAddr = "127.0.0.1".parse().unwrap();

        // Cheap method should have higher limits
        let cheap_config = limiter.tier_config(RateLimitTier::Cheap).unwrap();
        assert!(cheap_config.max_rps >= config.max_rps);

        // Verify cheap method is categorized correctly
        assert_eq!(
            RateLimitTier::from_method("getblockcount"),
            RateLimitTier::Cheap
        );
        assert_eq!(
            RateLimitTier::from_method("getversion"),
            RateLimitTier::Cheap
        );
    }

    #[test]
    fn test_scaled_zero_tier_blocks_when_limiter_enabled() {
        let limiter = GovernorRateLimiter::new(RateLimitConfig {
            max_rps: 1,
            burst: 1,
        });
        let ip: IpAddr = "127.0.0.1".parse().unwrap();

        assert_eq!(
            limiter.check_for_method(ip, "sendrawtransaction"),
            RateLimitCheckResult::Blocked
        );
        assert!(limiter.is_enabled());
    }

    #[test]
    fn test_rate_limit_tier_categorization() {
        assert_eq!(
            RateLimitTier::from_method("getblockcount"),
            RateLimitTier::Cheap
        );
        assert_eq!(
            RateLimitTier::from_method("getversion"),
            RateLimitTier::Cheap
        );
        assert_eq!(
            RateLimitTier::from_method("invokefunction"),
            RateLimitTier::Expensive
        );
        assert_eq!(
            RateLimitTier::from_method("invokescript"),
            RateLimitTier::Expensive
        );
        assert_eq!(
            RateLimitTier::from_method("sendrawtransaction"),
            RateLimitTier::Write
        );
        assert_eq!(
            RateLimitTier::from_method("getblock"),
            RateLimitTier::Standard
        );
        assert_eq!(
            RateLimitTier::from_method("gettransaction"),
            RateLimitTier::Standard
        );
        assert_eq!(
            RateLimitTier::from_method("getproof"),
            RateLimitTier::Expensive
        );
        assert_eq!(
            RateLimitTier::from_method("getstateroot"),
            RateLimitTier::Standard
        );
    }

    #[test]
    fn test_check_required_with_method() {
        let config = RateLimitConfig {
            max_rps: 10,
            burst: 10,
        };
        let limiter = GovernorRateLimiter::new(config);
        let ip: IpAddr = "127.0.0.1".parse().unwrap();

        // Test with specific method
        let result = limiter.check_required(ip, Some("invokefunction"));
        assert!(result.is_allowed() || result == RateLimitCheckResult::Disabled);

        // Test without method (uses standard tier)
        let result = limiter.check_required(ip, None);
        assert!(result.is_allowed() || result == RateLimitCheckResult::Disabled);
    }

    #[test]
    fn test_is_enabled() {
        let enabled_limiter = GovernorRateLimiter::new(RateLimitConfig {
            max_rps: 10,
            burst: 10,
        });
        assert!(enabled_limiter.is_enabled());

        let disabled_limiter = GovernorRateLimiter::new(RateLimitConfig {
            max_rps: 0,
            burst: 0,
        });
        assert!(!disabled_limiter.is_enabled());
    }

    #[test]
    fn test_rate_limit_check_result_methods() {
        assert!(RateLimitCheckResult::Allowed.is_allowed());
        assert!(!RateLimitCheckResult::Allowed.is_blocked());

        assert!(!RateLimitCheckResult::Blocked.is_allowed());
        assert!(RateLimitCheckResult::Blocked.is_blocked());

        assert!(RateLimitCheckResult::Disabled.is_allowed());
        assert!(!RateLimitCheckResult::Disabled.is_blocked());
    }

    #[test]
    fn test_builder_pattern() {
        let limiter = RateLimiterBuilder::new(RateLimitConfig {
            max_rps: 100,
            burst: 200,
        })
        .with_tier_config(
            RateLimitTier::Expensive,
            RateLimitConfig {
                max_rps: 5,
                burst: 10,
            },
        )
        .build();

        let expensive_config = limiter.tier_config(RateLimitTier::Expensive).unwrap();
        assert_eq!(expensive_config.max_rps, 5);
        assert_eq!(expensive_config.burst, 10);
    }
}
