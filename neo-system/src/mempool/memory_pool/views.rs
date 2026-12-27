use super::MemoryPool;
use crate::mempool::pool_item::PriorityKey;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::Transaction;
use std::sync::Arc;

impl MemoryPool {
    /// Observe a live local quarantine without pruning expired records.
    #[must_use]
    pub fn has_live_quarantine(&self, hash: &UInt256, now_ms: u64) -> bool {
        #[cfg(feature = "quarantine")]
        {
            self.live_quarantine(hash, now_ms).is_some()
        }
        #[cfg(not(feature = "quarantine"))]
        {
            let _ = (hash, now_ms);
            false
        }
    }

    /// Returns the highest-priority verified transactions, sorted in descending order by fee.
    /// Uses `Arc<Transaction>` to avoid expensive cloning of transaction data.
    pub fn get_sorted_verified_transactions(&self, limit: usize) -> Vec<Arc<Transaction>> {
        self.verified
            .by_priority_descending()
            .take(limit)
            .map(|item| Arc::clone(&item.transaction))
            .collect()
    }

    /// internal int SortedTxCount => _sortedTransactions.Count;
    #[cfg(test)]
    pub(crate) fn sorted_tx_count(&self) -> usize {
        self.verified.sorted_len()
    }

    /// internal int UnverifiedSortedTxCount => _unverifiedSortedTransactions.Count;
    #[cfg(test)]
    pub(crate) fn unverified_sorted_tx_count(&self) -> usize {
        self.unverified.sorted_len()
    }

    /// public int Count
    pub fn count(&self) -> usize {
        self.verified.len() + self.unverified.len()
    }

    /// public int VerifiedCount => _unsortedTransactions.Count;
    pub fn verified_count(&self) -> usize {
        self.verified.len()
    }

    /// Monotonic revision counter bumped whenever the verified pool index changes.
    #[must_use]
    pub fn verified_revision(&self) -> u64 {
        self.verified.revision()
    }

    /// public int UnVerifiedCount => _unverifiedTransactions.Count;
    pub fn unverified_count(&self) -> usize {
        self.unverified.len()
    }

    /// public bool ContainsKey(UInt256 hash)
    pub fn contains_key(&self, hash: &UInt256) -> bool {
        self.verified.contains_key(hash) || self.unverified.contains_key(hash)
    }

    /// Hashes of every verified transaction, without ordering guarantees.
    pub fn verified_hashes(&self) -> Vec<UInt256> {
        self.verified.keys().copied().collect()
    }

    /// Hashes of every unverified transaction, without ordering guarantees.
    pub fn unverified_hashes(&self) -> Vec<UInt256> {
        self.unverified.keys().copied().collect()
    }

    /// Returns the total number of transactions in the pool attributed to `sender` in O(1).
    pub fn sender_transaction_count(&self, sender: &UInt160) -> usize {
        self.sender_counts.get(sender).copied().unwrap_or(0)
    }

    /// Returns `true` when `sender` has at least `threshold` transactions in the pool in O(1).
    pub(crate) fn sender_transaction_count_reaches(
        &self,
        sender: &UInt160,
        threshold: usize,
    ) -> bool {
        if threshold == 0 {
            return true;
        }
        self.sender_transaction_count(sender) >= threshold
    }

    pub(super) fn lowest_priority_key(&self) -> Option<PriorityKey> {
        match (
            self.verified.lowest_priority(),
            self.unverified.lowest_priority(),
        ) {
            (None, None) => None,
            (Some(v), None) => Some(v),
            (None, Some(u)) => Some(u),
            (Some(v), Some(u)) => {
                if v != u && v > u {
                    Some(u)
                } else {
                    Some(v)
                }
            }
        }
    }

    /// Returns `true` when the top `expected.len()` verified transactions match
    /// `expected` in exact priority order (and automatic quarantine is inactive
    /// or empty). Neo transaction hashes alone do not identify the witnesses.
    #[must_use]
    pub fn top_verified_hashes_match(&self, expected: &[UInt256]) -> bool {
        self.top_verified_transactions_match(expected, |_, _| true)
    }

    /// Check a verified prefix in priority order, including the caller's
    /// requirements on each live body. No pool entries are cloned.
    pub fn top_verified_transactions_match(
        &self,
        expected: &[UInt256],
        mut matches: impl FnMut(&UInt256, &Transaction) -> bool,
    ) -> bool {
        #[cfg(feature = "quarantine")]
        if self.quarantine_config.automatic_enabled && !self.quarantine.is_empty() {
            return false;
        }
        if expected.len() > self.verified.sorted_len() {
            return false;
        }
        let mut entries = self.verified.by_priority_descending();
        expected.iter().all(|hash| {
            entries
                .next()
                .is_some_and(|item| item.priority.hash == *hash && matches(hash, &item.transaction))
        })
    }

    /// Returns true if the pool has capacity for a transaction with at least the given priority.
    pub(crate) fn can_transaction_fit_in_pool(&self, tx: &Transaction) -> bool {
        if self.count() < self.capacity {
            return true;
        }

        let Some(lowest) = self.lowest_priority_key() else {
            return false;
        };
        let tx_priority = PriorityKey::from_tx(tx);
        if lowest > tx_priority {
            return false;
        }
        if self.ai_min_eviction_bump_bps > 0 && !tx_priority.high_priority && !lowest.high_priority
        {
            let base = i128::from(lowest.fee_per_byte.max(0));
            let min_fpb_bump =
                ((base * i128::from(self.ai_min_eviction_bump_bps) + 9_999) / 10_000).max(1) as i64;
            return tx_priority.fee_per_byte >= lowest.fee_per_byte.saturating_add(min_fpb_bump);
        }
        true
    }

    /// Attempts to fetch a transaction from either the verified or unverified sets.
    /// Returns `Arc<Transaction>` to avoid expensive cloning.
    pub fn try_get(&self, hash: &UInt256) -> Option<Arc<Transaction>> {
        if let Some(item) = self.verified.get(hash) {
            return Some(Arc::clone(&item.transaction));
        }
        self.unverified
            .get(hash)
            .map(|item| Arc::clone(&item.transaction))
    }

    /// Attempts to fetch a transaction along with whether it resides in the
    /// verified queue (`true`) or unverified queue (`false`), without scanning.
    pub fn try_get_with_verified(&self, hash: &UInt256) -> Option<(Arc<Transaction>, bool)> {
        if let Some(item) = self.verified.get(hash) {
            return Some((Arc::clone(&item.transaction), true));
        }
        self.unverified
            .get(hash)
            .map(|item| (Arc::clone(&item.transaction), false))
    }

    /// Returns all verified transactions without any ordering guarantees.
    /// Uses `Arc<Transaction>` to avoid expensive cloning.
    pub fn verified_transactions_vec(&self) -> Vec<Arc<Transaction>> {
        self.verified
            .values()
            .map(|item| Arc::clone(&item.transaction))
            .collect()
    }

    /// Returns all unverified transactions currently tracked by the mempool.
    /// Uses `Arc<Transaction>` to avoid expensive cloning.
    pub fn unverified_transactions_vec(&self) -> Vec<Arc<Transaction>> {
        self.unverified
            .values()
            .map(|item| Arc::clone(&item.transaction))
            .collect()
    }

    /// Returns all transactions (verified followed by unverified) currently tracked by the mempool.
    /// Uses `Arc<Transaction>` to avoid expensive cloning.
    pub fn all_transactions_vec(&self) -> Vec<Arc<Transaction>> {
        self.verified_transactions_vec()
            .into_iter()
            .chain(self.unverified_transactions_vec())
            .collect()
    }

    /// Returns verified and unverified transactions as separate vectors,
    /// sorted in descending priority order.
    /// Uses `Arc<Transaction>` to avoid expensive cloning.
    pub fn verified_and_unverified_transactions(
        &self,
    ) -> (Vec<Arc<Transaction>>, Vec<Arc<Transaction>>) {
        let verified_capacity = self.verified.sorted_len();
        let unverified_capacity = self.unverified.sorted_len();

        let mut verified = Vec::with_capacity(verified_capacity);
        let mut unverified = Vec::with_capacity(unverified_capacity);

        verified.extend(
            self.verified
                .by_priority_descending()
                .map(|item| Arc::clone(&item.transaction)),
        );
        unverified.extend(
            self.unverified
                .by_priority_descending()
                .map(|item| Arc::clone(&item.transaction)),
        );
        (verified, unverified)
    }

    /// Returns an iterator over verified transactions in descending priority order.
    /// Uses `Arc<Transaction>` to avoid expensive cloning.
    pub fn iter_verified(&self) -> impl Iterator<Item = Arc<Transaction>> + '_ {
        self.verified
            .by_priority_descending()
            .map(|item| Arc::clone(&item.transaction))
    }

    /// Returns an iterator over unverified transactions in descending priority order.
    /// Uses `Arc<Transaction>` to avoid expensive cloning.
    pub fn iter_unverified(&self) -> impl Iterator<Item = Arc<Transaction>> + '_ {
        self.unverified
            .by_priority_descending()
            .map(|item| Arc::clone(&item.transaction))
    }
}

// IReadOnlyCollection<Transaction> implementation
impl IntoIterator for MemoryPool {
    type Item = Transaction;
    type IntoIter = std::vec::IntoIter<Transaction>;

    fn into_iter(self) -> Self::IntoIter {
        let MemoryPool {
            verified,
            unverified,
            ..
        } = self;

        let mut transactions = verified.into_transactions();
        transactions.extend(unverified.into_transactions());
        transactions.into_iter()
    }
}

impl IntoIterator for &MemoryPool {
    type Item = Transaction;
    type IntoIter = std::vec::IntoIter<Transaction>;

    fn into_iter(self) -> Self::IntoIter {
        // Collect all transactions - this requires cloning since we're borrowing self
        let total_len = self.verified.len() + self.unverified.len();
        let mut transactions = Vec::with_capacity(total_len);
        transactions.extend(
            self.verified
                .values()
                .map(|item| item.transaction.as_ref().clone()),
        );
        transactions.extend(
            self.unverified
                .values()
                .map(|item| item.transaction.as_ref().clone()),
        );
        transactions.into_iter()
    }
}
