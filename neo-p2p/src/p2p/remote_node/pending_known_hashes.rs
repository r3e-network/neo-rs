//! Tracks recently announced hashes to avoid duplicate inventory processing.
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use neo_primitives::UInt256;

/// Tracks hashes announced by peers to avoid re-requesting/duplicating inventories.
pub(crate) struct PendingKnownHashes {
    inner: HashMap<UInt256, Instant>,
    order: VecDeque<(UInt256, Instant)>,
    capacity: usize,
}

/// Maximum TTL for pending hashes (60 seconds).
/// Entries older than this will be pruned on next try_add operation.
pub(super) const PENDING_KNOWN_HASH_TTL: Duration = Duration::from_secs(60);

impl PendingKnownHashes {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            inner: HashMap::with_capacity(capacity.max(1)),
            order: VecDeque::with_capacity(capacity.max(1)),
            capacity,
        }
    }

    pub(crate) fn contains(&self, hash: &UInt256) -> bool {
        self.inner.contains_key(hash)
    }

    fn compact_if_bloated(&mut self) {
        let limit = self.capacity.saturating_mul(4).max(64);
        if self.order.len() > limit {
            self.order
                .retain(|(hash, timestamp)| self.inner.get(hash).copied() == Some(*timestamp));
        }
    }

    /// Attempts to add a hash to the pending set.
    /// Automatically prunes stale entries and enforces capacity limits.
    pub(crate) fn try_add(&mut self, hash: UInt256, timestamp: Instant) -> bool {
        // Auto-prune entries older than MAX_PENDING_TTL
        if let Some(cutoff) = timestamp.checked_sub(PENDING_KNOWN_HASH_TTL) {
            self.prune_older_than(cutoff);
        }

        // If at capacity after pruning, remove oldest live entry to make room
        if self.inner.len() >= self.capacity && !self.inner.is_empty() {
            while let Some((oldest_hash, oldest_ts)) = self.order.pop_front() {
                if self.inner.get(&oldest_hash).copied() == Some(oldest_ts) {
                    self.inner.remove(&oldest_hash);
                    break;
                }
            }
        }

        if self.inner.contains_key(&hash) {
            return false;
        }

        self.inner.insert(hash, timestamp);
        self.order.push_back((hash, timestamp));
        self.compact_if_bloated();
        true
    }

    pub(crate) fn remove(&mut self, hash: &UInt256) -> bool {
        self.inner.remove(hash).is_some()
    }

    pub(crate) fn clear(&mut self) {
        self.inner.clear();
        self.order.clear();
    }

    pub(crate) fn prune_older_than(&mut self, cutoff: Instant) -> usize {
        let mut removed = 0;
        while let Some(&(front_hash, front_ts)) = self.order.front() {
            if front_ts >= cutoff {
                break;
            }
            self.order.pop_front();
            if self.inner.get(&front_hash).copied() == Some(front_ts) {
                self.inner.remove(&front_hash);
                removed += 1;
            }
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::PendingKnownHashes;
    use neo_primitives::UInt256;
    use std::time::{Duration, Instant};

    fn make_hash(byte: u8) -> UInt256 {
        let mut data = [0u8; 32];
        data[0] = byte;
        UInt256::from(data)
    }

    #[test]
    fn prune_older_than_removes_stale_front_entries() {
        let now = Instant::now();
        let mut cache = PendingKnownHashes::new(4);

        cache.try_add(
            make_hash(1),
            now.checked_sub(Duration::from_secs(55))
                .expect("clock history"),
        );
        cache.try_add(
            make_hash(2),
            now.checked_sub(Duration::from_secs(5))
                .expect("clock history"),
        );

        let removed = cache.prune_older_than(
            now.checked_sub(Duration::from_secs(30))
                .expect("clock history"),
        );
        assert_eq!(removed, 1);
        assert!(!cache.contains(&make_hash(1)));
        assert!(cache.contains(&make_hash(2)));
    }

    #[test]
    fn try_add_evicts_oldest_when_full() {
        let now = Instant::now();
        let mut cache = PendingKnownHashes::new(2);

        assert!(cache.try_add(make_hash(1), now));
        assert!(cache.try_add(make_hash(2), now));
        assert!(cache.try_add(make_hash(3), now));

        assert!(!cache.contains(&make_hash(1)));
        assert!(cache.contains(&make_hash(2)));
        assert!(cache.contains(&make_hash(3)));
    }

    #[test]
    fn duplicate_add_does_not_refresh_timestamp_when_not_full() {
        let now = Instant::now();
        let mut cache = PendingKnownHashes::new(4);
        let hash = make_hash(1);

        assert!(cache.try_add(hash, now));
        assert!(!cache.try_add(hash, now + Duration::from_secs(1)));

        assert_eq!(*cache.inner.get(&hash).unwrap(), now);
    }

    #[test]
    fn contains_does_not_promote_recency() {
        let now = Instant::now();
        let mut cache = PendingKnownHashes::new(2);

        assert!(cache.try_add(make_hash(1), now));
        assert!(cache.try_add(make_hash(2), now));
        assert!(cache.contains(&make_hash(1)));
        assert!(cache.try_add(make_hash(3), now));

        assert!(!cache.contains(&make_hash(1)));
        assert!(cache.contains(&make_hash(2)));
        assert!(cache.contains(&make_hash(3)));
    }

    #[test]
    fn full_duplicate_preserves_legacy_eviction_before_duplicate_check() {
        let now = Instant::now();
        let mut cache = PendingKnownHashes::new(2);

        assert!(cache.try_add(make_hash(1), now));
        assert!(cache.try_add(make_hash(2), now));
        assert!(!cache.try_add(make_hash(2), now + Duration::from_secs(1)));

        assert!(!cache.contains(&make_hash(1)));
        assert!(cache.contains(&make_hash(2)));
        assert_eq!(cache.inner.len(), 1);
    }

    #[test]
    fn zero_capacity_matches_legacy_single_entry_behavior() {
        let now = Instant::now();
        let mut cache = PendingKnownHashes::new(0);

        assert!(cache.try_add(make_hash(1), now));
        assert!(cache.try_add(make_hash(2), now));

        assert!(!cache.contains(&make_hash(1)));
        assert!(cache.contains(&make_hash(2)));
        assert_eq!(cache.inner.len(), 1);
    }

    #[test]
    fn remove_keeps_remaining_fifo_order() {
        let now = Instant::now();
        let mut cache = PendingKnownHashes::new(3);

        assert!(cache.try_add(make_hash(1), now));
        assert!(cache.try_add(make_hash(2), now));
        assert!(cache.try_add(make_hash(3), now));
        assert!(cache.remove(&make_hash(2)));
        assert!(cache.try_add(make_hash(4), now));
        assert!(cache.try_add(make_hash(5), now));

        assert!(!cache.contains(&make_hash(1)));
        assert!(!cache.contains(&make_hash(2)));
        assert!(cache.contains(&make_hash(3)));
        assert!(cache.contains(&make_hash(4)));
        assert!(cache.contains(&make_hash(5)));
    }

    #[test]
    fn clear_removes_all_hashes() {
        let now = Instant::now();
        let mut cache = PendingKnownHashes::new(2);

        cache.try_add(make_hash(1), now);
        cache.try_add(make_hash(2), now);
        cache.clear();

        assert!(!cache.contains(&make_hash(1)));
        assert!(!cache.contains(&make_hash(2)));
        assert_eq!(cache.inner.len(), 0);
    }

    #[test]
    fn lazy_remove_reinsertion_and_compaction_preserve_fifo() {
        let now = Instant::now();
        let mut cache = PendingKnownHashes::new(2);

        assert!(cache.try_add(make_hash(1), now));
        assert!(cache.try_add(make_hash(2), now));
        assert!(cache.remove(&make_hash(1)));
        assert!(cache.try_add(make_hash(1), now + Duration::from_secs(1)));
        assert_eq!(cache.inner.len(), 2);

        // Adding a third item must evict hash(2), not the newly re-inserted hash(1).
        assert!(cache.try_add(make_hash(3), now + Duration::from_secs(2)));
        assert!(cache.contains(&make_hash(1)));
        assert!(!cache.contains(&make_hash(2)));
        assert!(cache.contains(&make_hash(3)));
    }
}
