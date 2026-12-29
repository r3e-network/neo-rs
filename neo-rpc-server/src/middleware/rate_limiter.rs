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
    sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Minimum dynamic per-IP throttle TTL (5 seconds).
const MIN_THROTTLE_TTL_MS: u64 = 5_000;
/// Maximum dynamic per-IP throttle TTL (15 minutes).
const MAX_THROTTLE_TTL_MS: u64 = 900_000;
/// Maximum tracked throttled IPs.
const MAX_THROTTLED_IPS: usize = 4_096;
/// Rolling window for per-IP blocked-request strike tracking (30 seconds).
const BLOCKED_STRIKE_WINDOW_MS: u64 = 30_000;
/// Maximum tracked offending IP strike buckets.
const MAX_STRIKE_IPS: usize = 4_096;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

const fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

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
        match crate::rpc_helpers::rpc_method_key(method).as_ref() {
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
            | "getwalletunclaimedgas"
            | "getnep17balances"
            | "getnep11balances"
            | "getnep11properties"
            | "getnep11propertiesbycontracthashtokenid"
            | "getapplicationlog"
            | "experimental_getblockapplicationlogs"
            | "experimental_getblocktransfers"
            | "experimental_getblocktransfersrange"
            | "experimental_getbatchnep17balances"
            | "experimental_validaterawtransaction"
            | "experimental_getstoragewithproof"
            | "experimental_agentsimulatetransaction"
            | "experimental_debugtracetransaction"
            | "experimental_debugtraceblock"
            | "experimental_debugtracescript" => Self::Expensive,

            // Write operations
            "sendrawtransaction" | "submitblock" | "sendrawtransactionencrypted" | "relay" => {
                Self::Write
            }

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
                if default_config.max_rps > 0 && default_config.burst > 0 {
                    tracing::warn!(
                        ?tier,
                        default_max_rps = default_config.max_rps,
                        default_burst = default_config.burst,
                        tier_max_rps = config.max_rps,
                        tier_burst = config.burst,
                        "Derived RPC rate-limit tier scaled down to 0 and will fail closed (blocking all requests in this tier); raise default max_rps/burst or configure an explicit tier override"
                    );
                }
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
    created_at: Instant,
    last_access: DashMap<IpAddr, Instant>,
    next_housekeeping_probe_ms: AtomicU64,
    housekeeping: parking_lot::Mutex<Housekeeping>,
    /// Dynamic cost multiplier (`1..=10`) applied to non-`Cheap` tiers during DoS pressure.
    cost_multiplier: AtomicU32,
    /// Temporarily throttled client IPs (`ip -> expires_at_unix_ms`).
    throttled_ips: DashMap<IpAddr, u64>,
    throttled_ip_count: AtomicUsize,
    /// Rolling 30-second blocked-request strikes per IP (`ip -> (count, window_start_unix_ms)`).
    ip_blocked_strikes: DashMap<IpAddr, (u32, u64)>,
    /// Cumulative number of requests blocked by this limiter.
    blocked_total: AtomicU64,
    /// Whether rate limiting is enabled
    enabled: bool,
}

impl std::fmt::Debug for GovernorRateLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GovernorRateLimiter")
            .field("tier_configs", &self.tier_configs)
            .field("tracked_ips", &self.last_access.len())
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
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
            created_at: Instant::now(),
            last_access: DashMap::new(),
            next_housekeeping_probe_ms: AtomicU64::new(0),
            housekeeping: parking_lot::Mutex::new(Housekeeping::default()),
            cost_multiplier: AtomicU32::new(1),
            throttled_ips: DashMap::new(),
            throttled_ip_count: AtomicUsize::new(0),
            ip_blocked_strikes: DashMap::new(),
            blocked_total: AtomicU64::new(0),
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
        let ip = normalize_ip(ip);
        // Explicit per-IP throttle applies immediately even before quota lookup.
        if self.is_ip_throttled(&ip) {
            self.record_blocked_hit(ip);
            return RateLimitCheckResult::Blocked;
        }

        // Return early if rate limiting is disabled
        if !self.enabled {
            return RateLimitCheckResult::Disabled;
        }

        let Some(tier_limiter) = self.tier_limiters.get(&tier) else {
            self.record_blocked_hit(ip);
            return RateLimitCheckResult::Blocked;
        };

        // Avoid exclusive shard write-lock contention for hot IPs (reverse
        // proxies / explorers / batch entries): refresh timestamps at 10s
        // granularity (60x finer than the 10-minute stale window).
        const LAST_ACCESS_REFRESH_INTERVAL: Duration = Duration::from_secs(10);
        let now = Instant::now();
        let (is_new_ip, needs_write) = match self.last_access.get(&ip) {
            Some(entry) => (
                false,
                now.saturating_duration_since(*entry.value()) >= LAST_ACCESS_REFRESH_INTERVAL,
            ),
            None => (true, true),
        };
        if is_new_ip {
            // Keep the address tables within bounds before admitting a new IP.
            self.run_housekeeping(now, true);
        } else {
            self.run_housekeeping(now, false);
        }
        if needs_write {
            self.last_access.insert(ip, now);
        }
        let multiplier = self.cost_multiplier();
        let allowed = if multiplier > 1 && tier != RateLimitTier::Cheap {
            let max_burst = self.tier_configs.get(&tier).map_or(1, |c| c.burst.max(1));
            let cost = NonZeroU32::new(multiplier.min(max_burst)).unwrap_or(NonZeroU32::MIN);
            matches!(tier_limiter.limiter.check_key_n(&ip, cost), Ok(Ok(())))
        } else {
            tier_limiter.limiter.check_key(&ip).is_ok()
        };

        if allowed {
            RateLimitCheckResult::Allowed
        } else {
            self.record_blocked_hit(ip);
            RateLimitCheckResult::Blocked
        }
    }

    /// Sets the dynamic request-cost multiplier (clamped to `1..=10`).
    pub fn set_cost_multiplier(&self, multiplier: u32) -> u32 {
        let clamped = multiplier.clamp(1, 10);
        self.cost_multiplier.store(clamped, Ordering::Release);
        clamped
    }

    /// Returns the current dynamic request-cost multiplier (`1..=10`).
    #[must_use]
    pub fn cost_multiplier(&self) -> u32 {
        self.cost_multiplier.load(Ordering::Acquire).clamp(1, 10)
    }

    /// Temporarily throttles all HTTP/RPC requests from `ip` for `ttl_ms`
    /// (clamped to `5s..=15m`).
    pub fn throttle_ip(&self, ip: IpAddr, ttl_ms: u64) -> u64 {
        let ip = normalize_ip(ip);
        let now = now_unix_ms();
        let clamped_ttl = ttl_ms.clamp(MIN_THROTTLE_TTL_MS, MAX_THROTTLE_TTL_MS);
        let expires_at = now.saturating_add(clamped_ttl);
        if !self.throttled_ips.contains_key(&ip) && self.throttled_ips.len() >= MAX_THROTTLED_IPS {
            let mut removed = 0usize;
            self.throttled_ips.retain(|_, exp| {
                let keep = *exp > now;
                if !keep {
                    removed = removed.saturating_add(1);
                }
                keep
            });
            if removed > 0 {
                self.throttled_ip_count
                    .fetch_sub(removed, Ordering::Release);
            }
            if self.throttled_ips.len() >= MAX_THROTTLED_IPS
                && let Some(oldest) = self
                    .throttled_ips
                    .iter()
                    .min_by_key(|e| *e.value())
                    .map(|e| *e.key())
                && self.throttled_ips.remove(&oldest).is_some()
            {
                self.throttled_ip_count.fetch_sub(1, Ordering::Release);
            }
        }
        // Increment before inserting so a concurrent remove/retain can never observe
        // the inserted entry before its count increment (preventing usize underflow).
        self.throttled_ip_count.fetch_add(1, Ordering::Release);
        if self.throttled_ips.insert(ip, expires_at).is_some() {
            self.throttled_ip_count.fetch_sub(1, Ordering::Release);
        }
        expires_at
    }

    /// Releases an explicit throttle on `ip`, returning `true` if one was active.
    pub fn release_ip(&self, ip: &IpAddr) -> bool {
        let ip = normalize_ip(*ip);
        if self.throttled_ips.remove(&ip).is_some() {
            self.throttled_ip_count.fetch_sub(1, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Returns `true` if `ip` is currently explicitly throttled.
    #[must_use]
    pub fn is_ip_throttled(&self, ip: &IpAddr) -> bool {
        if self.throttled_ip_count.load(Ordering::Acquire) == 0 {
            return false;
        }
        let ip = normalize_ip(*ip);
        let Some(entry) = self.throttled_ips.get(&ip) else {
            return false;
        };
        let expires_at = *entry.value();
        drop(entry);
        let now = now_unix_ms();
        if expires_at > now {
            true
        } else {
            if self
                .throttled_ips
                .remove_if(&ip, |_, exp| *exp <= now)
                .is_some()
            {
                self.throttled_ip_count.fetch_sub(1, Ordering::Release);
            }
            false
        }
    }

    /// Returns the count of currently active throttled IPs (pruning expired entries).
    #[must_use]
    pub fn active_throttled_ip_count(&self) -> usize {
        if self.throttled_ip_count.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let now = now_unix_ms();
        let mut removed = 0usize;
        self.throttled_ips.retain(|_, exp| {
            let keep = *exp > now;
            if !keep {
                removed = removed.saturating_add(1);
            }
            keep
        });
        if removed > 0 {
            self.throttled_ip_count
                .fetch_sub(removed, Ordering::Release);
        }
        self.throttled_ip_count.load(Ordering::Acquire)
    }

    /// Records a blocked request hit for `ip` in the rolling 30-second strike window.
    pub fn record_blocked_hit(&self, ip: IpAddr) {
        let ip = normalize_ip(ip);
        let now = now_unix_ms();
        self.blocked_total.fetch_add(1, Ordering::Relaxed);
        if !self.ip_blocked_strikes.contains_key(&ip)
            && self.ip_blocked_strikes.len() >= MAX_STRIKE_IPS
        {
            let cutoff = now.saturating_sub(BLOCKED_STRIKE_WINDOW_MS);
            self.ip_blocked_strikes
                .retain(|_, (_, start)| *start > cutoff);
            if self.ip_blocked_strikes.len() >= MAX_STRIKE_IPS
                && let Some(oldest) = self
                    .ip_blocked_strikes
                    .iter()
                    .min_by_key(|e| e.value().1)
                    .map(|e| *e.key())
            {
                self.ip_blocked_strikes.remove(&oldest);
            }
        }
        let mut entry = self.ip_blocked_strikes.entry(ip).or_insert((0, now));
        if now.saturating_sub(entry.1) >= BLOCKED_STRIKE_WINDOW_MS {
            *entry = (1, now);
        } else {
            entry.0 = entry.0.saturating_add(1);
        }
    }

    /// Returns the cumulative number of blocked requests recorded by this limiter.
    #[must_use]
    pub fn blocked_total(&self) -> u64 {
        self.blocked_total.load(Ordering::Acquire)
    }

    /// Returns the top flooding IPs in the active 30-second window sorted descending by strikes.
    #[must_use]
    pub fn top_flooding_ips(&self, limit: usize) -> Vec<(IpAddr, u32)> {
        if self.ip_blocked_strikes.is_empty() || limit == 0 {
            return Vec::new();
        }
        let cutoff = now_unix_ms().saturating_sub(BLOCKED_STRIKE_WINDOW_MS);
        self.ip_blocked_strikes
            .retain(|_, (_, start)| *start > cutoff);
        let mut out: Vec<(IpAddr, u32)> = self
            .ip_blocked_strikes
            .iter()
            .map(|e| (*e.key(), e.value().0))
            .collect();
        out.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));
        out.truncate(limit);
        out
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

    fn elapsed_ms(&self, now: Instant) -> u64 {
        u64::try_from(now.saturating_duration_since(self.created_at).as_millis())
            .unwrap_or(u64::MAX)
    }

    /// Drops addresses nobody used for ten minutes, and, when a client keeps
    /// arriving from new addresses faster than that, the ones used least
    /// recently. Nothing runs while few addresses are tracked, and each pass
    /// runs on one thread at a time.
    fn run_housekeeping(&self, now: Instant, force_probe: bool) {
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
        const PROBE_INTERVAL_MS: u64 = 1_000;

        let now_ms = self.elapsed_ms(now);
        if !force_probe && now_ms < self.next_housekeeping_probe_ms.load(Ordering::Relaxed) {
            return;
        }
        let tracked = self.last_access.len();
        if tracked <= MAX_ENTRIES {
            self.next_housekeeping_probe_ms
                .store(now_ms.saturating_add(PROBE_INTERVAL_MS), Ordering::Relaxed);
            return;
        }

        let Some(mut housekeeping) = self.housekeeping.try_lock() else {
            return;
        };
        let sweep = housekeeping
            .stale_sweep
            .is_none_or(|at| now.duration_since(at) >= CLEANUP_INTERVAL);
        let evict = tracked > HARD_CAP
            && housekeeping
                .eviction
                .is_none_or(|at| now.duration_since(at) >= EVICTION_INTERVAL);
        if !sweep && !evict {
            self.next_housekeeping_probe_ms
                .store(now_ms.saturating_add(PROBE_INTERVAL_MS), Ordering::Relaxed);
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
        self.next_housekeeping_probe_ms
            .store(now_ms.saturating_add(PROBE_INTERVAL_MS), Ordering::Relaxed);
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
#[derive(Debug)]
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
mod tests;
