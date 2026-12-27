//! Request deduplication for the Oracle service.
//!
//! Tracks in-flight and recently-completed request URLs to avoid
//! redundant fetches within a configurable TTL window.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::time::{Duration, SystemTime};

/// TTL for request deduplication cache (5 minutes).
pub const DEDUP_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

/// TTL for finished request cache (3 days).
pub const FINISHED_CACHE_TTL: Duration = Duration::from_secs(3 * 24 * 60 * 60);

/// Boundary semantics for expiry checks.
#[derive(Debug, Clone, Copy)]
pub enum ExpiryBoundary {
    /// Entry expires when elapsed > ttl.
    Exclusive,
    /// Entry expires when elapsed >= ttl.
    Inclusive,
}

impl ExpiryBoundary {
    /// Returns true if the entry should be retained given elapsed time and TTL.
    pub fn retains(self, elapsed: Duration, ttl: Duration) -> bool {
        match self {
            Self::Exclusive => elapsed < ttl,
            Self::Inclusive => elapsed <= ttl,
        }
    }
}

/// Maximum entries retained in an `ExpiringSet`.
const DEFAULT_MAX_EXPIRING_SET_ENTRIES: usize = 65_536;

/// A set of entries that expire after a TTL.
#[derive(Debug)]
pub struct ExpiringSet<T> {
    entries: HashMap<T, SystemTime>,
    ttl: Duration,
    max_entries: usize,
}

impl<T> ExpiringSet<T>
where
    T: Eq + Hash + Clone,
{
    /// Creates a new expiring set with the given TTL.
    pub fn new(ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            ttl,
            max_entries: DEFAULT_MAX_EXPIRING_SET_ENTRIES,
        }
    }

    /// Inserts an entry with a specific timestamp, evicting expired or oldest entries if at capacity.
    pub fn insert_at(&mut self, key: T, timestamp: SystemTime) {
        if !self.entries.contains_key(&key) && self.entries.len() >= self.max_entries {
            self.prune_expired(timestamp, ExpiryBoundary::Inclusive);
            if self.entries.len() >= self.max_entries
                && let Some(oldest_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, ts)| *ts)
                    .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }
        self.entries.insert(key, timestamp);
    }

    /// Checks if the set contains the key (regardless of expiry).
    pub fn contains<Q>(&self, key: &Q) -> bool
    where
        T: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.entries.contains_key(key)
    }

    /// Checks if the set contains a fresh (non-expired) entry for the key.
    pub fn contains_fresh<Q>(&self, key: &Q, now: SystemTime) -> bool
    where
        T: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.entries.get(key).is_some_and(|timestamp| {
            now.duration_since(*timestamp)
                .is_ok_and(|elapsed| elapsed < self.ttl)
        })
    }

    /// Checks if the set contains a fresh entry, removing an expired entry in O(1)
    /// while preserving future-timestamped entries (never treated as fresh).
    pub fn check_fresh_or_evict<Q>(&mut self, key: &Q, now: SystemTime) -> bool
    where
        T: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let Some(&timestamp) = self.entries.get(key) else {
            return false;
        };
        match now.duration_since(timestamp) {
            Ok(elapsed) if elapsed < self.ttl => true,
            Ok(_) => {
                self.entries.remove(key);
                false
            }
            Err(_) => false,
        }
    }

    /// Removes expired entries based on the boundary semantics.
    pub fn prune_expired(&mut self, now: SystemTime, boundary: ExpiryBoundary) {
        let ttl = self.ttl;
        self.entries.retain(|_, timestamp| {
            now.duration_since(*timestamp)
                .map_or(true, |elapsed| boundary.retains(elapsed, ttl))
        });
    }

    /// Retire an incomplete response when its worker is cancelled.
    pub(crate) fn remove(&mut self, key: &T) {
        self.entries.remove(key);
    }

    /// Returns the number of entries in the set.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns true if the set is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Deduplication state tracking in-flight and completed request IDs.
#[derive(Debug)]
pub struct OracleDedupState {
    /// Recently completed request IDs with their completion timestamps.
    pub completed: ExpiringSet<u64>,
    /// Request IDs currently being processed.
    pub in_flight: HashSet<u64>,
}

impl Default for OracleDedupState {
    fn default() -> Self {
        Self {
            completed: ExpiringSet::new(DEDUP_CACHE_TTL),
            in_flight: HashSet::new(),
        }
    }
}

impl OracleDedupState {
    /// Prunes expired entries from the completed set.
    pub fn prune_expired_completed(&mut self, now: SystemTime) {
        self.completed.prune_expired(now, ExpiryBoundary::Exclusive);
    }

    /// Checks if a request ID was recently completed.
    pub fn is_recent_completed(&self, request_id: u64, now: SystemTime) -> bool {
        self.completed.contains_fresh(&request_id, now)
    }

    /// Checks if a request ID was recently completed, evicting an expired entry in O(1).
    pub fn check_recent_completed_or_evict(&mut self, request_id: u64, now: SystemTime) -> bool {
        self.completed.check_fresh_or_evict(&request_id, now)
    }

    /// Marks a request ID as in-flight.
    pub fn start(&mut self, request_id: u64) {
        self.in_flight.insert(request_id);
    }

    /// Marks a request ID as completed and removes it from in-flight.
    pub fn complete(&mut self, request_id: u64, timestamp: SystemTime) {
        self.in_flight.remove(&request_id);
        self.completed.insert_at(request_id, timestamp);
    }

    /// Removes a request ID from the in-flight set (on error/timeout).
    pub fn cleanup_in_flight(&mut self, request_id: u64) {
        self.in_flight.remove(&request_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_state_tracks_in_flight_and_completed() {
        let mut state = OracleDedupState::default();
        let request_id = 42;
        let now = SystemTime::now();

        state.start(request_id);
        assert!(state.in_flight.contains(&request_id));
        assert!(!state.in_flight.contains(&(request_id + 1)));
        assert_eq!(state.completed.len(), 0);

        state.complete(request_id, now);
        assert!(!state.in_flight.contains(&request_id));
        assert_eq!(state.completed.len(), 1);
        assert!(state.is_recent_completed(request_id, now));
        assert!(!state.is_recent_completed(request_id + 1, now));
    }

    #[test]
    fn dedup_state_prunes_expired_entries() {
        let mut state = OracleDedupState::default();
        let request_id = 77;
        let expired = SystemTime::now() - DEDUP_CACHE_TTL - Duration::from_secs(1);

        state.completed.insert_at(request_id, expired);
        assert_eq!(state.completed.len(), 1);

        state.prune_expired_completed(SystemTime::now());
        assert_eq!(state.completed.len(), 0);
    }

    #[test]
    fn expiring_set_contains_fresh_respects_ttl() {
        let mut set = ExpiringSet::new(Duration::from_secs(60));
        let now = SystemTime::now();

        set.insert_at("key", now);
        assert!(set.contains_fresh("key", now));
        assert!(set.contains_fresh("key", now + Duration::from_secs(30)));
        assert!(!set.contains_fresh("key", now + Duration::from_secs(61)));
    }
}
