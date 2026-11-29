//! Peer policy primitives: inbound rate limiting, reputation tracking, bans.
//!
//! Migrated from `neo-core::network::p2p` (task 199). These are transport-level
//! security-hardening utilities shared by the connection-accept path and the
//! local-node peer registry:
//!
//! * [`InboundRateLimiter`] — token-bucket limiter for inbound connections.
//! * [`PeerReputation`] / [`PeerReputationTracker`] — per-IP reputation scores.
//! * [`BanEntry`] / [`BanList`] — expiring IP bans.
//! * [`validate_peer_endpoint`] — pre-connection endpoint sanity checks.

use governor::{
    DefaultDirectRateLimiter, Quota, RateLimiter, middleware::StateInformationMiddleware,
};
use neo_primitives::time_provider::unix_secs;
use std::collections::HashMap;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

/// Default maximum inbound connections per second (token bucket rate limiter).
pub const DEFAULT_INBOUND_CONNECTION_RATE: usize = 10;

/// Default burst size for inbound connection rate limiter.
pub const DEFAULT_INBOUND_CONNECTION_BURST: usize = 20;

/// Default reputation threshold below which a peer is considered misbehaving.
pub const DEFAULT_REPUTATION_THRESHOLD: i32 = -100;

/// Ban duration applied when a peer's reputation falls below the threshold.
///
/// Short on purpose: a misjudged peer is let back in within the hour, and a
/// repeat offence escalates (see [`BanList::ban`]).
pub const BASE_BAN_DURATION: Duration = Duration::from_secs(3600);

/// Longest term an escalated ban can reach (24 hours).
pub const DEFAULT_BAN_DURATION: Duration = Duration::from_secs(86400);

/// Reputation score changes for various peer behaviors.
pub mod reputation {
    use std::time::Duration;

    /// Reputation penalty for protocol violations.
    pub const PROTOCOL_VIOLATION: i32 = -50;
    /// Reputation penalty for sending invalid data.
    pub const INVALID_DATA: i32 = -30;
    /// Reputation penalty for relaying a block that fails verification.
    pub const INVALID_BLOCK: i32 = -50;
    /// Reputation reward for successful handshake.
    pub const SUCCESSFUL_HANDSHAKE: i32 = 10;
    /// Reputation reward for valid block relay.
    pub const VALID_BLOCK_RELAY: i32 = 5;
    /// Reputation reward for valid transaction relay.
    pub const VALID_TRANSACTION_RELAY: i32 = 1;
    /// Highest score a well-behaved peer can bank against later faults.
    pub const MAX_SCORE: i32 = 100;
    /// Idle time after which a score moves one point back toward zero.
    pub const DECAY_INTERVAL: Duration = Duration::from_secs(600);
}

/// A fault that is attributable to the peer behind an address.
///
/// Only these lower a reputation score. Transport errors, timeouts and local
/// policy refusals say nothing about the peer's intent and are never scored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeerFault {
    /// The peer broke a wire-level rule (message before handshake, wrong
    /// payload type).
    ProtocolViolation,
    /// The peer sent data that could not be decoded.
    InvalidMessage,
    /// The peer relayed a block that failed verification.
    InvalidBlock,
}

impl PeerFault {
    /// Score change applied for this fault.
    pub const fn penalty(self) -> i32 {
        match self {
            Self::ProtocolViolation => reputation::PROTOCOL_VIOLATION,
            Self::InvalidMessage => reputation::INVALID_DATA,
            Self::InvalidBlock => reputation::INVALID_BLOCK,
        }
    }

    /// Short lowercase name used in ban reasons and logs.
    pub const fn label(self) -> &'static str {
        match self {
            Self::ProtocolViolation => "protocol violation",
            Self::InvalidMessage => "invalid message",
            Self::InvalidBlock => "invalid block",
        }
    }
}

/// A useful action by a peer that raises its reputation score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeerContribution {
    /// Completed the version/verack handshake.
    HandshakeSuccess,
    /// Relayed a block that passed verification.
    ValidBlock,
    /// Relayed a transaction that passed verification.
    ValidTransaction,
}

impl PeerContribution {
    /// Score change applied for this contribution.
    pub const fn reward(self) -> i32 {
        match self {
            Self::HandshakeSuccess => reputation::SUCCESSFUL_HANDSHAKE,
            Self::ValidBlock => reputation::VALID_BLOCK_RELAY,
            Self::ValidTransaction => reputation::VALID_TRANSACTION_RELAY,
        }
    }
}

/// Token bucket rate limiter for inbound connections.
#[derive(Debug)]
pub struct InboundRateLimiter {
    limiter: DefaultDirectRateLimiter<StateInformationMiddleware>,
    burst_size: usize,
    rate_per_sec: f64,
    last_available_tokens: f64,
    last_update: Instant,
    disabled: bool,
}

impl InboundRateLimiter {
    /// Creates a new rate limiter with the specified rate and burst size.
    pub fn new(rate_per_sec: usize, burst_size: usize) -> Self {
        let disabled = rate_per_sec == 0 || burst_size == 0;
        let quota = inbound_quota(rate_per_sec, burst_size);
        Self {
            limiter: RateLimiter::direct(quota).with_middleware::<StateInformationMiddleware>(),
            burst_size,
            rate_per_sec: rate_per_sec as f64,
            last_available_tokens: if disabled { 0.0 } else { burst_size as f64 },
            last_update: Instant::now(),
            disabled,
        }
    }

    /// Attempts to acquire a token. Returns true if a token was available.
    pub fn acquire(&mut self) -> bool {
        if self.disabled {
            return false;
        }

        self.last_update = Instant::now();
        match self.limiter.check() {
            Ok(snapshot) => {
                self.last_available_tokens = snapshot.remaining_burst_capacity() as f64;
                true
            }
            Err(_) => {
                self.last_available_tokens = 0.0;
                false
            }
        }
    }

    /// Returns the current number of available tokens.
    pub fn available_tokens(&self) -> f64 {
        if self.disabled {
            return 0.0;
        }

        let elapsed = Instant::now()
            .duration_since(self.last_update)
            .as_secs_f64();
        (self.last_available_tokens + elapsed * self.rate_per_sec).min(self.burst_size as f64)
    }
}

fn inbound_quota(rate_per_sec: usize, burst_size: usize) -> Quota {
    let rate = NonZeroU32::new(rate_per_sec.clamp(1, u32::MAX as usize) as u32)
        .expect("clamped rate is non-zero");
    let burst = NonZeroU32::new(burst_size.clamp(1, u32::MAX as usize) as u32)
        .expect("clamped burst is non-zero");
    Quota::per_second(rate).allow_burst(burst)
}

impl Default for InboundRateLimiter {
    fn default() -> Self {
        Self::new(
            DEFAULT_INBOUND_CONNECTION_RATE,
            DEFAULT_INBOUND_CONNECTION_BURST,
        )
    }
}

#[cfg(test)]
mod inbound_rate_limiter_tests {
    use super::InboundRateLimiter;

    #[test]
    fn inbound_rate_limiter_allows_initial_burst_then_rejects() {
        let mut limiter = InboundRateLimiter::new(10, 2);

        assert!(limiter.acquire());
        assert!(limiter.acquire());
        assert!(!limiter.acquire());
        assert!(limiter.available_tokens() < 1.0);
    }

    #[test]
    fn inbound_rate_limiter_zero_capacity_rejects() {
        let mut limiter = InboundRateLimiter::new(10, 0);

        assert!(!limiter.acquire());
        assert_eq!(limiter.available_tokens(), 0.0);
    }
}

/// Peer reputation tracking for identifying misbehaving peers.
#[derive(Debug, Clone)]
pub struct PeerReputation {
    /// Current reputation score.
    pub score: i32,
    /// Number of violations recorded.
    pub violations: u32,
    /// Last time the peer was seen.
    pub last_seen: Option<Instant>,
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

impl Default for PeerReputation {
    fn default() -> Self {
        Self::new()
    }
}

/// Ban list entry for a misbehaving peer.
#[derive(Debug, Clone)]
pub struct BanEntry {
    /// IP address of the banned peer.
    pub ip: IpAddr,
    /// Unix second the ban was issued. Kept on the wall clock, not a
    /// monotonic one, so the term can be written out and read back after a
    /// restart (see [`BanList::restore`]).
    pub banned_at: u64,
    /// Duration of the ban.
    pub duration: Duration,
    /// Reason for the ban.
    pub reason: String,
}

impl BanEntry {
    /// Creates a new ban entry.
    pub fn new(ip: IpAddr, duration: Duration, reason: impl Into<String>) -> Self {
        Self {
            ip,
            banned_at: unix_secs(),
            duration,
            reason: reason.into(),
        }
    }

    fn elapsed_secs(&self) -> u64 {
        unix_secs().saturating_sub(self.banned_at)
    }

    /// Returns true if the ban has expired. A zero-length term is expired at
    /// once.
    pub fn is_expired(&self) -> bool {
        self.elapsed_secs() >= self.duration.as_secs()
    }

    /// Returns the remaining time until the ban expires.
    pub fn remaining(&self) -> Duration {
        self.duration
            .saturating_sub(Duration::from_secs(self.elapsed_secs()))
    }

    /// Unix second the ban ends.
    pub fn expires_at_unix(&self) -> u64 {
        self.banned_at.saturating_add(self.duration.as_secs())
    }
}

/// Manages a list of banned peers with automatic expiration.
#[derive(Debug, Clone, Default)]
pub struct BanList {
    /// Banned IP addresses with their ban details.
    bans: HashMap<IpAddr, BanEntry>,
}

impl BanList {
    /// Creates a new empty ban list.
    pub fn new() -> Self {
        Self {
            bans: HashMap::new(),
        }
    }

    /// Bans a peer for the specified duration.
    ///
    /// An address banned again after its previous term expired serves twice
    /// that term, up to [`DEFAULT_BAN_DURATION`], so a peer that keeps
    /// misbehaving is kept out progressively longer. A ban issued while one is
    /// already active never shortens it.
    pub fn ban(&mut self, ip: IpAddr, duration: Duration, reason: impl Into<String>) {
        let duration = match self.bans.get(&ip) {
            Some(previous) if previous.is_expired() => duration.max(
                previous
                    .duration
                    .saturating_mul(2)
                    .min(DEFAULT_BAN_DURATION),
            ),
            Some(previous) => previous.duration.max(duration),
            None => duration,
        };
        let entry = BanEntry::new(ip, duration, reason);
        self.bans.insert(ip, entry);
    }

    /// Unbans a peer.
    pub fn unban(&mut self, ip: &IpAddr) -> bool {
        self.bans.remove(ip).is_some()
    }

    /// Builds the list from bans read back after a restart. Terms that have
    /// already run out are dropped: nothing is left to enforce.
    pub fn restore(entries: impl IntoIterator<Item = BanEntry>) -> Self {
        Self {
            bans: entries
                .into_iter()
                .filter(|entry| !entry.is_expired())
                .map(|entry| (entry.ip, entry))
                .collect(),
        }
    }

    /// Returns true if the IP address is currently banned.
    pub fn is_banned(&self, ip: &IpAddr) -> bool {
        self.bans.get(ip).is_some_and(|entry| !entry.is_expired())
    }

    /// Returns the ban entry for an IP if it exists and is active.
    pub fn get_ban(&self, ip: &IpAddr) -> Option<&BanEntry> {
        self.bans.get(ip).filter(|entry| !entry.is_expired())
    }

    /// Removes expired bans and returns the count of removed entries.
    pub fn cleanup_expired(&mut self) -> usize {
        let before = self.bans.len();
        self.bans.retain(|_, entry| !entry.is_expired());
        before - self.bans.len()
    }

    /// Returns the number of active bans.
    pub fn active_ban_count(&self) -> usize {
        self.bans.values().filter(|e| !e.is_expired()).count()
    }

    /// Returns all active bans.
    pub fn active_bans(&self) -> Vec<&BanEntry> {
        self.bans.values().filter(|e| !e.is_expired()).collect()
    }
}

#[cfg(test)]
mod ban_list_tests {
    use super::{BanEntry, BanList, unix_secs};
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Duration;

    fn test_ip(octet: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, octet))
    }

    fn expired_entry(ip: IpAddr) -> BanEntry {
        BanEntry {
            ip,
            banned_at: unix_secs().saturating_sub(3),
            duration: Duration::from_secs(1),
            reason: "expired".to_string(),
        }
    }

    #[test]
    fn ban_list_restore_keeps_only_the_terms_still_running() {
        let now = unix_secs();
        let running = test_ip(9);
        let expired = test_ip(10);
        let bans = BanList::restore([
            BanEntry {
                ip: running,
                banned_at: now,
                duration: Duration::from_secs(3600),
                reason: "restored".to_string(),
            },
            expired_entry(expired),
            BanEntry {
                ip: running,
                banned_at: now.saturating_sub(60),
                duration: Duration::from_secs(3600),
                reason: "restored".to_string(),
            },
        ]);

        assert!(bans.is_banned(&running));
        assert_eq!(
            bans.get_ban(&running).expect("active").expires_at_unix(),
            now + 3540
        );
        assert!(!bans.is_banned(&expired));
        assert_eq!(bans.active_ban_count(), 1);
    }

    #[test]
    fn ban_list_reports_active_ban_and_metadata() {
        let mut bans = BanList::new();
        let ip = test_ip(1);

        bans.ban(ip, Duration::from_secs(60), "invalid message");

        let entry = bans.get_ban(&ip).expect("active ban entry");
        assert_eq!(entry.ip, ip);
        assert_eq!(entry.reason, "invalid message");
        assert!(entry.remaining() <= Duration::from_secs(60));
        assert!(bans.is_banned(&ip));
        assert_eq!(bans.active_ban_count(), 1);
    }

    #[test]
    fn ban_list_unban_removes_active_ban() {
        let mut bans = BanList::new();
        let ip = test_ip(2);

        bans.ban(ip, Duration::from_secs(60), "manual");

        assert!(bans.unban(&ip));
        assert!(!bans.unban(&ip));
        assert!(!bans.is_banned(&ip));
        assert_eq!(bans.active_ban_count(), 0);
    }

    #[test]
    fn ban_list_cleanup_expired_returns_removed_count() {
        let mut bans = BanList::new();
        let active = test_ip(3);
        let expired = test_ip(4);

        bans.ban(active, Duration::from_secs(60), "active");
        bans.bans.insert(expired, expired_entry(expired));

        assert!(!bans.is_banned(&expired));
        assert_eq!(bans.cleanup_expired(), 1);
        assert_eq!(bans.active_ban_count(), 1);
        assert!(bans.is_banned(&active));
    }

    #[test]
    fn ban_list_active_bans_exclude_expired_entries() {
        let mut bans = BanList::new();
        let active = test_ip(5);
        let expired = test_ip(6);

        bans.ban(active, Duration::from_secs(60), "active");
        bans.bans.insert(expired, expired_entry(expired));

        let active_bans = bans.active_bans();
        assert_eq!(active_bans.len(), 1);
        assert_eq!(active_bans[0].ip, active);
        assert_eq!(active_bans[0].reason, "active");
    }

    fn expired_term(ip: IpAddr, duration: Duration) -> BanEntry {
        BanEntry {
            ip,
            banned_at: unix_secs().saturating_sub(duration.as_secs() + 1),
            duration,
            reason: "expired term".to_string(),
        }
    }

    #[test]
    fn ban_list_escalates_repeat_offences_up_to_the_cap() {
        let mut bans = BanList::new();
        let ip = test_ip(7);
        let base = super::BASE_BAN_DURATION;

        bans.ban(ip, base, "first");
        assert_eq!(bans.get_ban(&ip).expect("active").duration, base);

        bans.bans.insert(ip, expired_term(ip, base));
        bans.ban(ip, base, "second");
        assert_eq!(bans.get_ban(&ip).expect("active").duration, base * 2);

        bans.bans.insert(ip, expired_term(ip, base * 64));
        bans.ban(ip, base, "persistent");
        assert_eq!(
            bans.get_ban(&ip).expect("active").duration,
            super::DEFAULT_BAN_DURATION
        );
    }

    #[test]
    fn ban_list_reban_while_active_never_shortens_the_term() {
        let mut bans = BanList::new();
        let ip = test_ip(8);
        let base = super::BASE_BAN_DURATION;

        bans.ban(ip, base, "first");
        bans.ban(ip, Duration::from_secs(1), "again");

        assert_eq!(bans.get_ban(&ip).expect("active").duration, base);
        assert_eq!(bans.get_ban(&ip).expect("active").reason, "again");
    }
}

/// Validates a peer endpoint before connection.
pub fn validate_peer_endpoint(endpoint: &std::net::SocketAddr) -> Result<(), &'static str> {
    let ip = endpoint.ip();

    // Reject unspecified addresses (0.0.0.0, ::)
    if ip.is_unspecified() {
        return Err("unspecified address not allowed");
    }

    // Reject multicast addresses
    if ip.is_multicast() {
        return Err("multicast address not allowed");
    }

    // Reject broadcast addresses (255.255.255.255)
    if let IpAddr::V4(v4) = ip
        && v4.octets() == [255, 255, 255, 255]
    {
        return Err("broadcast address not allowed");
    }

    // Reject port 0
    if endpoint.port() == 0 {
        return Err("port 0 not allowed");
    }

    // Reject port > 65535 (implicitly handled by u16)

    Ok(())
}

#[cfg(test)]
mod validate_peer_endpoint_tests {
    use super::validate_peer_endpoint;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    fn endpoint(ip: IpAddr, port: u16) -> SocketAddr {
        SocketAddr::new(ip, port)
    }

    #[test]
    fn validate_peer_endpoint_accepts_unicast() {
        let addr = endpoint(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 20333);
        assert!(validate_peer_endpoint(&addr).is_ok());
    }

    #[test]
    fn validate_peer_endpoint_rejects_bad_addresses() {
        assert!(
            validate_peer_endpoint(&endpoint(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 20333)).is_err()
        );
        assert!(
            validate_peer_endpoint(&endpoint(IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)), 20333))
                .is_err()
        );
        assert!(validate_peer_endpoint(&endpoint(IpAddr::V4(Ipv4Addr::BROADCAST), 20333)).is_err());
        assert!(
            validate_peer_endpoint(&endpoint(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 0)).is_err()
        );
    }
}

/// Shared peer reputation tracker for the P2P network.
#[derive(Debug, Default)]
pub struct PeerReputationTracker {
    /// Map of IP addresses to their reputation scores.
    reputations: RwLock<HashMap<IpAddr, PeerReputation>>,
}

impl PeerReputationTracker {
    /// Creates a new reputation tracker.
    pub fn new() -> Self {
        Self {
            reputations: RwLock::new(HashMap::new()),
        }
    }

    /// Gets or creates the reputation for a peer.
    pub async fn get_reputation(&self, ip: IpAddr) -> PeerReputation {
        let reputations = self.reputations.read().await;
        reputations.get(&ip).cloned().unwrap_or_default()
    }

    /// Adjusts the reputation score for a peer.
    pub async fn adjust_reputation(&self, ip: IpAddr, delta: i32) {
        let mut reputations = self.reputations.write().await;
        reputations.entry(ip).or_default().adjust_score(delta);
    }

    /// Records a fault committed by the peer behind `ip` and returns its
    /// updated reputation.
    pub async fn record_fault(&self, ip: IpAddr, fault: PeerFault) -> PeerReputation {
        let mut reputations = self.reputations.write().await;
        let reputation = reputations.entry(ip).or_default();
        reputation.adjust_score(fault.penalty());
        reputation.clone()
    }

    /// Records a successful contribution from a peer.
    pub async fn record_contribution(&self, ip: IpAddr, contribution: PeerContribution) {
        self.adjust_reputation(ip, contribution.reward()).await;
    }

    /// Returns true if the peer is considered misbehaving.
    pub async fn is_misbehaving(&self, ip: IpAddr, threshold: i32) -> bool {
        let reputation = self.get_reputation(ip).await;
        reputation.is_misbehaving(threshold)
    }

    /// Cleans up old reputation entries and returns the count removed.
    pub async fn cleanup_old_entries(&self, max_age: Duration) -> usize {
        let mut reputations = self.reputations.write().await;
        let before = reputations.len();
        let now = Instant::now();
        reputations.retain(|_, rep| {
            rep.last_seen
                .is_none_or(|last| now.duration_since(last) < max_age)
        });
        before - reputations.len()
    }
}

#[cfg(test)]
mod peer_reputation_tracker_tests {
    use super::{DEFAULT_REPUTATION_THRESHOLD, PeerContribution, PeerFault, PeerReputationTracker};
    use std::net::{IpAddr, Ipv4Addr};

    fn peer_ip(octet: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, octet))
    }

    #[tokio::test]
    async fn peer_crosses_the_threshold_only_after_enough_faults() {
        let tracker = PeerReputationTracker::new();
        let ip = peer_ip(1);

        let reputation = tracker.record_fault(ip, PeerFault::ProtocolViolation).await;
        assert_eq!(reputation.score, PeerFault::ProtocolViolation.penalty());
        assert_eq!(reputation.violations, 1);
        assert!(
            !tracker
                .is_misbehaving(ip, DEFAULT_REPUTATION_THRESHOLD)
                .await
        );

        tracker.record_fault(ip, PeerFault::ProtocolViolation).await;
        assert!(
            tracker
                .is_misbehaving(ip, DEFAULT_REPUTATION_THRESHOLD)
                .await
        );
    }

    #[tokio::test]
    async fn handshake_credit_does_not_mask_repeated_faults() {
        let tracker = PeerReputationTracker::new();
        let ip = peer_ip(2);

        tracker
            .record_contribution(ip, PeerContribution::HandshakeSuccess)
            .await;
        for _ in 0..3 {
            tracker.record_fault(ip, PeerFault::InvalidBlock).await;
        }

        assert!(
            tracker
                .is_misbehaving(ip, DEFAULT_REPUTATION_THRESHOLD)
                .await
        );
    }

    #[tokio::test]
    async fn scores_are_tracked_per_address() {
        let tracker = PeerReputationTracker::new();
        let offender = peer_ip(3);
        let bystander = peer_ip(4);

        tracker
            .record_fault(offender, PeerFault::InvalidMessage)
            .await;

        assert_eq!(tracker.get_reputation(bystander).await.score, 0);
    }
}
