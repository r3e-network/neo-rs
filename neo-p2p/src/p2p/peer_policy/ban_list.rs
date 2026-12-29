//! Expiring peer IP ban entries and ban list management.

use super::DEFAULT_BAN_DURATION;
use neo_primitives::time_provider::unix_secs;
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;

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

/// Canonicalizes IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to plain IPv4
/// so bans, reputation scores, and endpoint validation cannot be evaded via dual-stack sockets.
#[inline]
pub(crate) fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// Canonicalizes ban/reputation keys by collapsing non-loopback IPv6 addresses
/// to their `/64` prefix so attackers cannot evade bans by rotating interface IDs.
#[inline]
pub(crate) fn ban_key_ip(ip: IpAddr) -> IpAddr {
    match normalize_ip(ip) {
        IpAddr::V6(v6) if !v6.is_loopback() => {
            let s = v6.segments();
            IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        other => other,
    }
}

impl BanEntry {
    /// Creates a new ban entry.
    pub fn new(ip: IpAddr, duration: Duration, reason: impl Into<String>) -> Self {
        Self {
            ip: ban_key_ip(ip),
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

/// Upper bound on tracked banned IP entries (bounds memory under IPv6 `/64` churn).
pub(super) const MAX_BAN_ENTRIES: usize = 16_384;
/// Retention window for repeat-offender escalation durations after expiry (7 days).
const ESCALATION_MEMORY_SECS: u64 = 7 * 86_400;

/// Manages a list of banned peers with automatic expiration.
#[derive(Debug, Clone, Default)]
pub struct BanList {
    /// Banned IP addresses with their ban details.
    bans: HashMap<IpAddr, BanEntry>,
    /// Prior expired ban `(duration, expires_at_unix)` retained for repeat-offender escalation.
    prior_durations: HashMap<IpAddr, (Duration, u64)>,
}

impl BanList {
    /// Creates a new empty ban list.
    pub fn new() -> Self {
        Self {
            bans: HashMap::new(),
            prior_durations: HashMap::new(),
        }
    }

    /// Bans a peer for the specified duration.
    ///
    /// An address banned again after its previous term expired serves twice
    /// that term, up to [`DEFAULT_BAN_DURATION`], so a peer that keeps
    /// misbehaving is kept out progressively longer. A ban issued while one is
    /// already active never shortens it.
    pub fn ban(&mut self, ip: IpAddr, duration: Duration, reason: impl Into<String>) {
        let ip = ban_key_ip(ip);
        let now = unix_secs();
        let duration = match self.bans.get(&ip) {
            Some(previous) if previous.is_expired() => {
                self.prior_durations.remove(&ip);
                if now.saturating_sub(previous.expires_at_unix()) < ESCALATION_MEMORY_SECS {
                    duration.max(
                        previous
                            .duration
                            .saturating_mul(2)
                            .min(DEFAULT_BAN_DURATION),
                    )
                } else {
                    duration
                }
            }
            Some(previous) => {
                self.prior_durations.remove(&ip);
                previous.duration.max(duration)
            }
            None => match self.prior_durations.remove(&ip) {
                Some((prev_dur, exp)) if now.saturating_sub(exp) < ESCALATION_MEMORY_SECS => {
                    duration.max(prev_dur.saturating_mul(2).min(DEFAULT_BAN_DURATION))
                }
                _ => duration,
            },
        };
        let entry = BanEntry::new(ip, duration, reason);
        self.bans.insert(ip, entry);
        self.enforce_capacity();
    }

    fn enforce_capacity(&mut self) {
        if self.bans.len() <= MAX_BAN_ENTRIES {
            return;
        }
        self.cleanup_expired();
        while self.bans.len() > MAX_BAN_ENTRIES {
            let Some(oldest_ip) = self
                .bans
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at_unix())
                .map(|(ip, _)| *ip)
            else {
                break;
            };
            self.bans.remove(&oldest_ip);
        }
    }

    /// Unbans a peer.
    pub fn unban(&mut self, ip: &IpAddr) -> bool {
        let ip = ban_key_ip(*ip);
        self.prior_durations.remove(&ip);
        self.bans.remove(&ip).is_some()
    }

    /// Builds the list from bans read back after a restart. Terms that have
    /// already run out are dropped: nothing is left to enforce.
    pub fn restore(entries: impl IntoIterator<Item = BanEntry>) -> Self {
        let mut bans: HashMap<IpAddr, BanEntry> = HashMap::new();
        for mut entry in entries.into_iter().filter(|entry| !entry.is_expired()) {
            entry.ip = ban_key_ip(entry.ip);
            match bans.get(&entry.ip) {
                Some(existing) if existing.expires_at_unix() >= entry.expires_at_unix() => {}
                _ => {
                    bans.insert(entry.ip, entry);
                }
            }
        }
        let mut list = Self {
            bans,
            prior_durations: HashMap::new(),
        };
        list.enforce_capacity();
        list
    }

    /// Returns true if the IP address is currently banned.
    pub fn is_banned(&self, ip: &IpAddr) -> bool {
        let ip = ban_key_ip(*ip);
        self.bans.get(&ip).is_some_and(|entry| !entry.is_expired())
    }

    /// Returns the ban entry for an IP if it exists and is active.
    pub fn get_ban(&self, ip: &IpAddr) -> Option<&BanEntry> {
        let ip = ban_key_ip(*ip);
        self.bans.get(&ip).filter(|entry| !entry.is_expired())
    }

    /// Removes expired bans and returns the count of removed entries.
    pub fn cleanup_expired(&mut self) -> usize {
        let now = unix_secs();
        let before = self.bans.len();
        let prior = &mut self.prior_durations;
        self.bans.retain(|ip, entry| {
            if entry.is_expired() {
                prior.insert(*ip, (entry.duration, entry.expires_at_unix()));
                false
            } else {
                true
            }
        });
        prior.retain(|_, &mut (_, exp)| now.saturating_sub(exp) < ESCALATION_MEMORY_SECS);
        while prior.len() > MAX_BAN_ENTRIES {
            let Some(oldest_ip) = prior
                .iter()
                .min_by_key(|(_, (_, exp))| *exp)
                .map(|(ip, _)| *ip)
            else {
                break;
            };
            prior.remove(&oldest_ip);
        }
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
            now + 3600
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
        let base = super::super::BASE_BAN_DURATION;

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
    fn ban_list_escalates_after_cleanup_and_resets_on_unban() {
        let mut bans = BanList::new();
        let ip = test_ip(9);
        let base = super::super::BASE_BAN_DURATION;

        bans.ban(ip, base, "first");
        bans.bans.insert(ip, expired_term(ip, base));
        assert_eq!(bans.cleanup_expired(), 1);
        bans.ban(ip, base, "second");
        assert_eq!(bans.get_ban(&ip).expect("active").duration, base * 2);

        assert!(bans.unban(&ip));
        bans.ban(ip, base, "fresh");
        assert_eq!(bans.get_ban(&ip).expect("active").duration, base);
    }

    #[test]
    fn ban_list_reban_while_active_never_shortens_the_term() {
        let mut bans = BanList::new();
        let ip = test_ip(8);
        let base = super::super::BASE_BAN_DURATION;

        bans.ban(ip, base, "first");
        bans.ban(ip, Duration::from_secs(1), "again");

        assert_eq!(bans.get_ban(&ip).expect("active").duration, base);
        assert_eq!(bans.get_ban(&ip).expect("active").reason, "again");
    }

    #[test]
    fn ban_list_restore_normalizes_ipv4_mapped_and_keeps_longer_expiry() {
        let now = unix_secs();
        let v4 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 42));
        let v4_mapped = IpAddr::V6(Ipv4Addr::new(192, 0, 2, 42).to_ipv6_mapped());

        let bans = BanList::restore(vec![
            BanEntry {
                ip: v4_mapped,
                banned_at: now,
                duration: Duration::from_secs(300),
                reason: "mapped".to_string(),
            },
            BanEntry {
                ip: v4,
                banned_at: now,
                duration: Duration::from_secs(100),
                reason: "shorter".to_string(),
            },
        ]);

        assert!(bans.is_banned(&v4));
        let entry = bans.get_ban(&v4).expect("restored ban");
        assert_eq!(entry.ip, v4);
        assert_eq!(entry.reason, "mapped");
        assert_eq!(entry.duration, Duration::from_secs(300));
    }

    #[test]
    fn ban_list_treats_ipv4_and_ipv4_mapped_ipv6_as_identical() {
        let mut bans = BanList::new();
        let v4 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 77));
        let v4_mapped = IpAddr::V6(Ipv4Addr::new(192, 0, 2, 77).to_ipv6_mapped());

        bans.ban(v4, Duration::from_secs(120), "flood");
        assert!(bans.is_banned(&v4));
        assert!(bans.is_banned(&v4_mapped));
        assert_eq!(bans.get_ban(&v4_mapped).expect("mapped lookup").ip, v4);

        assert!(bans.unban(&v4_mapped));
        assert!(!bans.is_banned(&v4));
        assert!(!bans.is_banned(&v4_mapped));

        bans.ban(v4_mapped, Duration::from_secs(120), "mapped ban");
        assert!(bans.is_banned(&v4));
        assert_eq!(bans.get_ban(&v4).expect("v4 lookup").ip, v4);
    }

    #[test]
    fn ban_list_enforces_max_entries_capacity() {
        let mut bans = BanList::new();
        for i in 0..=(super::MAX_BAN_ENTRIES + 64) {
            let octets = (i as u32).to_be_bytes();
            let ip = IpAddr::V4(Ipv4Addr::new(10, octets[1], octets[2], octets[3]));
            bans.ban(ip, Duration::from_secs(600), "churn");
        }
        assert!(bans.bans.len() <= super::MAX_BAN_ENTRIES);
    }

    #[test]
    fn ban_list_collapses_non_loopback_ipv6_to_slash64_prefix() {
        let mut bans = BanList::new();
        let a: IpAddr = "2001:db8:abcd:1234::1".parse().unwrap();
        let b: IpAddr = "2001:db8:abcd:1234:ffff:eeee:dddd:cccc".parse().unwrap();
        let other: IpAddr = "2001:db8:abcd:1235::1".parse().unwrap();

        bans.ban(a, Duration::from_secs(120), "ipv6 flood");
        assert!(bans.is_banned(&a));
        assert!(bans.is_banned(&b), "same /64 must share ban entry");
        assert!(
            !bans.is_banned(&other),
            "different /64 must remain unbanned"
        );
    }

    #[test]
    fn ban_list_skips_escalation_for_stale_expired_entry() {
        let mut bans = BanList::new();
        let now = unix_secs();
        let stale_ip = test_ip(41);
        let recent_ip = test_ip(42);
        bans.bans.insert(
            stale_ip,
            BanEntry {
                ip: stale_ip,
                banned_at: now.saturating_sub(super::ESCALATION_MEMORY_SECS + 100),
                duration: Duration::from_secs(60),
                reason: "old".to_string(),
            },
        );
        bans.bans.insert(
            recent_ip,
            BanEntry {
                ip: recent_ip,
                banned_at: now.saturating_sub(120),
                duration: Duration::from_secs(60),
                reason: "recent".to_string(),
            },
        );

        bans.ban(stale_ip, Duration::from_secs(10), "again");
        bans.ban(recent_ip, Duration::from_secs(10), "again");

        assert_eq!(
            bans.get_ban(&stale_ip).unwrap().duration,
            Duration::from_secs(10)
        );
        assert_eq!(
            bans.get_ban(&recent_ip).unwrap().duration,
            Duration::from_secs(120)
        );
    }
}
