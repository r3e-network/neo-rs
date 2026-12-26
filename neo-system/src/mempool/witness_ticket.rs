//! Epoch-scoped verified-witness ticket cache for zero-repeat validation.
//!
//! When a transaction passes witness pre-verification inside `neo-mempool`, a
//! [`VerifiedWitnessTicket`] records `(tx_hash, policy_epoch, valid_until_block)`
//! alongside optional predicted storage read/write hints. Downstream consensus
//! (`PrepareRequest`) and persistence paths can skip redundant witness
//! deserialization and ECDSA verification as long as the current
//! `policy_epoch` matches and `current_height < valid_until_block` (matching
//! Neo N3's `ValidUntilBlock <= blockIndex` expiration rule).
//!
//! Advancing `policy_epoch` (e.g., after any `PolicyContract` or committee
//! mutation) immediately invalidates all stale tickets in O(1).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

use neo_primitives::UInt256;
use parking_lot::RwLock;
use rustc_hash::FxHashMap;

/// Default maximum tickets held in memory.
pub const DEFAULT_WITNESS_TICKET_CAPACITY: usize = 50_000;

/// Verified witness credential bound to one policy epoch and expiration height.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedWitnessTicket {
    /// Transaction hash verified.
    pub tx_hash: UInt256,
    /// Policy/committee epoch under which the witness was verified.
    pub policy_epoch: u64,
    /// Exclusive expiration block height (`tx.valid_until_block`; expired when `current_height >= valid_until_block`).
    pub valid_until_block: u32,
    /// Optional predicted contract IDs touched (for DAG pre-scheduling).
    pub predicted_contracts: Vec<i32>,
}

#[derive(Debug)]
struct TicketCacheInner {
    current_epoch: u64,
    next_seq: u64,
    entries: FxHashMap<UInt256, (u64, VerifiedWitnessTicket)>,
    order: VecDeque<(u64, UInt256)>,
}

/// Thread-safe bounded cache of [`VerifiedWitnessTicket`] credentials.
#[derive(Debug)]
pub struct WitnessTicketCache {
    capacity: usize,
    current_epoch: AtomicU64,
    inner: RwLock<TicketCacheInner>,
}

impl Default for WitnessTicketCache {
    fn default() -> Self {
        Self::new(DEFAULT_WITNESS_TICKET_CAPACITY)
    }
}

impl WitnessTicketCache {
    /// Creates an empty ticket cache bounded to `capacity` entries.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            current_epoch: AtomicU64::new(0),
            inner: RwLock::new(TicketCacheInner {
                current_epoch: 0,
                next_seq: 0,
                entries: FxHashMap::default(),
                order: VecDeque::new(),
            }),
        }
    }

    /// Returns the active policy epoch.
    #[inline]
    #[must_use]
    pub fn current_epoch(&self) -> u64 {
        self.current_epoch.load(Ordering::Acquire)
    }

    /// Advances the active policy epoch, invalidating all prior tickets in O(1).
    pub fn advance_epoch(&self, new_epoch: u64) {
        let mut inner = self.inner.write();
        if new_epoch > inner.current_epoch {
            inner.current_epoch = new_epoch;
            self.current_epoch.store(new_epoch, Ordering::Release);
            inner.entries.clear();
            inner.order.clear();
        }
    }

    fn insert_locked(&self, inner: &mut TicketCacheInner, ticket: VerifiedWitnessTicket) {
        let hash = ticket.tx_hash;
        if !inner.entries.contains_key(&hash) {
            // Skip stale entries left behind by `remove()` so we neither exceed
            // `capacity` nor evict a freshly re-inserted live ticket.
            while inner.entries.len() >= self.capacity {
                let Some((seq, oldest)) = inner.order.pop_front() else {
                    break;
                };
                if inner
                    .entries
                    .get(&oldest)
                    .is_some_and(|(cur_seq, _)| *cur_seq == seq)
                {
                    inner.entries.remove(&oldest);
                }
            }
        }
        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.wrapping_add(1);
        inner.entries.insert(hash, (seq, ticket));
        inner.order.push_back((seq, hash));
        // Keep the tombstone-bearing FIFO queue bounded in-place in O(N), zero alloc/sort.
        let max_order = self.capacity.saturating_mul(2);
        if inner.order.len() > max_order {
            let entries = std::mem::take(&mut inner.entries);
            inner
                .order
                .retain(|(s, h)| entries.get(h).is_some_and(|(cur_s, _)| *cur_s == *s));
            inner.entries = entries;
        }
    }

    /// Inserts a verified ticket bound to the active policy epoch under a single lock.
    pub fn insert_for_current_epoch(&self, tx_hash: UInt256, valid_until_block: u32) {
        if self.capacity == 0 {
            return;
        }
        let mut inner = self.inner.write();
        let policy_epoch = inner.current_epoch;
        self.insert_locked(
            &mut inner,
            VerifiedWitnessTicket {
                tx_hash,
                policy_epoch,
                valid_until_block,
                predicted_contracts: Vec::new(),
            },
        );
    }

    /// Inserts a verified ticket only if it matches the active `current_epoch`.
    pub fn insert(&self, ticket: VerifiedWitnessTicket) {
        if self.capacity == 0 {
            return;
        }
        let mut inner = self.inner.write();
        if ticket.policy_epoch != inner.current_epoch {
            return;
        }
        self.insert_locked(&mut inner, ticket);
    }

    /// Looks up a still-valid ticket for `(tx_hash, current_epoch, current_height)`.
    #[must_use]
    pub fn get_valid(
        &self,
        tx_hash: &UInt256,
        current_epoch: u64,
        current_height: u32,
    ) -> Option<VerifiedWitnessTicket> {
        let inner = self.inner.read();
        if current_epoch != inner.current_epoch {
            return None;
        }
        let (_, ticket) = inner.entries.get(tx_hash)?;
        (ticket.policy_epoch == current_epoch && current_height < ticket.valid_until_block)
            .then(|| ticket.clone())
    }

    /// Removes a ticket (e.g., on block inclusion or mempool eviction).
    pub fn remove(&self, tx_hash: &UInt256) {
        self.inner.write().entries.remove(tx_hash);
    }

    /// Returns the count of currently live entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.read().entries.len()
    }

    /// Returns `true` when no tickets are cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.read().entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn witness_ticket_cache_enforces_epoch_invalidation_expiry_and_capacity() {
        let cache = WitnessTicketCache::new(2);
        let h1 = UInt256::from([1u8; 32]);
        let h2 = UInt256::from([2u8; 32]);
        let h3 = UInt256::from([3u8; 32]);

        cache.insert(VerifiedWitnessTicket {
            tx_hash: h1,
            policy_epoch: 0,
            valid_until_block: 100,
            predicted_contracts: vec![-6],
        });
        assert!(cache.get_valid(&h1, 0, 99).is_some());
        assert!(
            cache.get_valid(&h1, 0, 100).is_none(),
            "expired when current_height == valid_until_block"
        );
        assert!(cache.get_valid(&h1, 0, 101).is_none());
        assert!(cache.get_valid(&h1, 1, 50).is_none());

        cache.insert(VerifiedWitnessTicket {
            tx_hash: h2,
            policy_epoch: 0,
            valid_until_block: 200,
            predicted_contracts: vec![],
        });
        cache.insert(VerifiedWitnessTicket {
            tx_hash: h3,
            policy_epoch: 0,
            valid_until_block: 200,
            predicted_contracts: vec![],
        });
        assert!(cache.get_valid(&h1, 0, 50).is_none(), "h1 evicted");
        assert!(cache.get_valid(&h2, 0, 50).is_some());
        assert!(cache.get_valid(&h3, 0, 50).is_some());

        // Remove and re-insert `h2` so a stale queue entry exists for `h2`.
        // Adding `h1` must evict `h3` (oldest live), NOT the freshly re-inserted `h2`.
        cache.remove(&h2);
        cache.insert(VerifiedWitnessTicket {
            tx_hash: h2,
            policy_epoch: 0,
            valid_until_block: 200,
            predicted_contracts: vec![],
        });
        cache.insert(VerifiedWitnessTicket {
            tx_hash: h1,
            policy_epoch: 0,
            valid_until_block: 200,
            predicted_contracts: vec![],
        });
        assert_eq!(cache.len(), 2);
        assert!(
            cache.get_valid(&h2, 0, 50).is_some(),
            "fresh h2 must survive"
        );
        assert!(
            cache.get_valid(&h3, 0, 50).is_none(),
            "oldest live h3 evicted"
        );
        assert!(cache.get_valid(&h1, 0, 50).is_some());

        cache.advance_epoch(1);
        assert!(cache.is_empty());
        // Stale epoch ticket must be rejected on insert.
        cache.insert(VerifiedWitnessTicket {
            tx_hash: h1,
            policy_epoch: 0,
            valid_until_block: 500,
            predicted_contracts: vec![],
        });
        assert!(cache.is_empty());
    }
}
