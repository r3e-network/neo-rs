//! Peer endpoint validation and shared peer reputation tracker.

use super::{PeerContribution, PeerFault, PeerReputation, normalize_ip};
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

/// Validates a peer endpoint before connection.
pub fn validate_peer_endpoint(endpoint: &std::net::SocketAddr) -> Result<(), &'static str> {
    let ip = normalize_ip(endpoint.ip());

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

    #[test]
    fn validate_peer_endpoint_rejects_ipv4_mapped_bad_addresses() {
        let mapped_unspecified = IpAddr::V6(Ipv4Addr::UNSPECIFIED.to_ipv6_mapped());
        let mapped_multicast = IpAddr::V6(Ipv4Addr::new(224, 0, 0, 1).to_ipv6_mapped());
        let mapped_broadcast = IpAddr::V6(Ipv4Addr::BROADCAST.to_ipv6_mapped());
        let mapped_unicast = IpAddr::V6(Ipv4Addr::new(192, 0, 2, 10).to_ipv6_mapped());

        assert!(validate_peer_endpoint(&endpoint(mapped_unspecified, 20333)).is_err());
        assert!(validate_peer_endpoint(&endpoint(mapped_multicast, 20333)).is_err());
        assert!(validate_peer_endpoint(&endpoint(mapped_broadcast, 20333)).is_err());
        assert!(validate_peer_endpoint(&endpoint(mapped_unicast, 20333)).is_ok());
    }
}

/// Default maximum number of peer reputation entries retained in memory.
pub const MAX_REPUTATION_ENTRIES: usize = 16_384;

/// Default retention window before idle peer reputation entries expire.
pub const REPUTATION_ENTRY_MAX_AGE: Duration = Duration::from_secs(24 * 3600);

/// Shared peer reputation tracker for the P2P network.
#[derive(Debug)]
pub struct PeerReputationTracker {
    /// Map of normalized IP addresses to their reputation scores.
    reputations: RwLock<HashMap<IpAddr, PeerReputation>>,
    max_entries: usize,
}

impl Default for PeerReputationTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl PeerReputationTracker {
    /// Creates a new reputation tracker with [`MAX_REPUTATION_ENTRIES`].
    pub fn new() -> Self {
        Self::with_capacity(MAX_REPUTATION_ENTRIES)
    }

    /// Creates a reputation tracker capped at `max_entries` unique IPs.
    pub fn with_capacity(max_entries: usize) -> Self {
        Self {
            reputations: RwLock::new(HashMap::new()),
            max_entries: max_entries.max(1),
        }
    }

    #[inline]
    fn normalize_ip(ip: IpAddr) -> IpAddr {
        super::ban_list::ban_key_ip(ip)
    }

    fn ensure_capacity(reputations: &mut HashMap<IpAddr, PeerReputation>, max_entries: usize) {
        if reputations.len() < max_entries {
            return;
        }
        let now = Instant::now();
        reputations.retain(|_, rep| {
            rep.last_seen
                .is_none_or(|last| now.duration_since(last) < REPUTATION_ENTRY_MAX_AGE)
        });
        while reputations.len() >= max_entries {
            let evict_key = reputations
                .iter()
                .min_by_key(|(_, rep)| rep.last_seen)
                .map(|(ip, _)| *ip);
            let Some(evict_key) = evict_key else {
                break;
            };
            reputations.remove(&evict_key);
        }
    }

    /// Gets or creates the reputation for a peer.
    pub async fn get_reputation(&self, ip: IpAddr) -> PeerReputation {
        let ip = Self::normalize_ip(ip);
        let reputations = self.reputations.read().await;
        reputations.get(&ip).cloned().unwrap_or_default()
    }

    /// Adjusts the reputation score for a peer.
    pub async fn adjust_reputation(&self, ip: IpAddr, delta: i32) {
        let ip = Self::normalize_ip(ip);
        let mut reputations = self.reputations.write().await;
        if !reputations.contains_key(&ip) {
            Self::ensure_capacity(&mut reputations, self.max_entries);
        }
        reputations.entry(ip).or_default().adjust_score(delta);
    }

    /// Records a fault committed by the peer behind `ip` and returns its
    /// updated reputation.
    pub async fn record_fault(&self, ip: IpAddr, fault: PeerFault) -> PeerReputation {
        let ip = Self::normalize_ip(ip);
        let mut reputations = self.reputations.write().await;
        if !reputations.contains_key(&ip) {
            Self::ensure_capacity(&mut reputations, self.max_entries);
        }
        let reputation = reputations.entry(ip).or_default();
        reputation.adjust_score(fault.penalty());
        reputation.clone()
    }

    /// Records a successful contribution from a peer.
    pub async fn record_contribution(&self, ip: IpAddr, contribution: PeerContribution) {
        let ip = Self::normalize_ip(ip);
        let mut reputations = self.reputations.write().await;
        if !reputations.contains_key(&ip) {
            Self::ensure_capacity(&mut reputations, self.max_entries);
        }
        reputations
            .entry(ip)
            .or_default()
            .record_contribution(contribution);
    }

    /// Returns true if the peer is considered misbehaving.
    pub async fn is_misbehaving(&self, ip: IpAddr, threshold: i32) -> bool {
        let reputation = self.get_reputation(ip).await;
        reputation.is_misbehaving(threshold)
    }

    /// Returns up to `limit` peers whose reputation score is at or below `threshold`,
    /// sorted worst-first (ascending score, then descending violation count).
    pub async fn misbehaving_peers(&self, threshold: i32, limit: usize) -> Vec<(IpAddr, i32, u32)> {
        if limit == 0 {
            return Vec::new();
        }
        let reputations = self.reputations.read().await;
        collect_misbehaving(&reputations, threshold, limit)
    }

    /// Non-blocking snapshot variant of [`Self::misbehaving_peers`] for synchronous
    /// telemetry paths; returns an empty vector if the lock is currently contended.
    pub fn try_misbehaving_peers(&self, threshold: i32, limit: usize) -> Vec<(IpAddr, i32, u32)> {
        if limit == 0 {
            return Vec::new();
        }
        let Ok(reputations) = self.reputations.try_read() else {
            return Vec::new();
        };
        collect_misbehaving(&reputations, threshold, limit)
    }

    /// Returns the number of tracked IP addresses.
    pub async fn tracked_count(&self) -> usize {
        self.reputations.read().await.len()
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

fn collect_misbehaving(
    reputations: &HashMap<IpAddr, PeerReputation>,
    threshold: i32,
    limit: usize,
) -> Vec<(IpAddr, i32, u32)> {
    let mut entries: Vec<(IpAddr, i32, u32)> = reputations
        .iter()
        .filter(|(_, rep)| rep.is_misbehaving(threshold))
        .map(|(ip, rep)| (*ip, rep.score, rep.violations))
        .collect();
    entries.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| b.2.cmp(&a.2)));
    entries.truncate(limit);
    entries
}

#[cfg(test)]
mod peer_reputation_tracker_tests {
    use super::super::{DEFAULT_REPUTATION_THRESHOLD, PeerContribution, PeerFault};
    use super::PeerReputationTracker;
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
    async fn handshake_credit_cooldown_prevents_reconnect_farming() {
        let tracker = PeerReputationTracker::new();
        let ip = peer_ip(5);

        tracker.record_fault(ip, PeerFault::ProtocolViolation).await;
        assert_eq!(tracker.get_reputation(ip).await.score, -50);

        for _ in 0..10 {
            tracker
                .record_contribution(ip, PeerContribution::HandshakeSuccess)
                .await;
        }
        // Only the first HandshakeSuccess within cooldown can award +10.
        assert_eq!(tracker.get_reputation(ip).await.score, -40);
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

    #[tokio::test]
    async fn ipv4_mapped_ipv6_and_capacity_bounds_are_enforced() {
        let tracker = PeerReputationTracker::with_capacity(2);
        let v4 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
        let v4_mapped_v6: IpAddr = "::ffff:192.0.2.10".parse().expect("valid ipv4-mapped v6");

        tracker.record_fault(v4, PeerFault::InvalidMessage).await;
        tracker
            .record_fault(v4_mapped_v6, PeerFault::InvalidMessage)
            .await;
        assert_eq!(tracker.tracked_count().await, 1);
        assert_eq!(tracker.get_reputation(v4).await.violations, 2);

        tracker
            .record_fault(peer_ip(11), PeerFault::InvalidMessage)
            .await;
        tracker
            .record_fault(peer_ip(12), PeerFault::InvalidMessage)
            .await;
        assert_eq!(tracker.tracked_count().await, 2);
    }

    #[tokio::test]
    async fn ipv4_compatible_ipv6_is_not_conflated_with_ipv4() {
        let tracker = PeerReputationTracker::with_capacity(4);
        let v4 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
        let v4_compatible_v6: IpAddr = "::192.0.2.10".parse().expect("valid ipv4-compatible v6");

        tracker.record_fault(v4, PeerFault::InvalidMessage).await;
        tracker
            .record_fault(v4_compatible_v6, PeerFault::InvalidMessage)
            .await;
        assert_eq!(tracker.tracked_count().await, 2);
        assert_eq!(tracker.get_reputation(v4).await.violations, 1);
        assert_eq!(tracker.get_reputation(v4_compatible_v6).await.violations, 1);
    }

    #[tokio::test]
    async fn misbehaving_peers_sorts_worst_first_and_truncates() {
        let tracker = PeerReputationTracker::new();
        let mild = peer_ip(20);
        let severe = peer_ip(21);
        let worst = peer_ip(22);

        tracker
            .record_fault(mild, PeerFault::ProtocolViolation)
            .await; // -50
        tracker
            .record_fault(severe, PeerFault::ProtocolViolation)
            .await;
        tracker
            .record_fault(severe, PeerFault::ProtocolViolation)
            .await; // -100
        for _ in 0..3 {
            tracker
                .record_fault(worst, PeerFault::ProtocolViolation)
                .await; // -150
        }

        let top_two = tracker.misbehaving_peers(-50, 2).await;
        assert_eq!(top_two.len(), 2);
        assert_eq!(top_two[0].0, worst);
        assert_eq!(top_two[0].1, -150);
        assert_eq!(top_two[1].0, severe);
        assert_eq!(top_two[1].1, -100);

        let sync_two = tracker.try_misbehaving_peers(-50, 2);
        assert_eq!(sync_two, top_two);
    }
}
