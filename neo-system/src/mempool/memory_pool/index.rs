use crate::mempool::pool_item::{PoolItem, PriorityKey};
use neo_primitives::UInt256;
use neo_protocol::payloads::Transaction;
use rustc_hash::FxHashMap;
use std::collections::BTreeSet;
#[cfg(feature = "quarantine")]
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct PoolIndex {
    transactions: FxHashMap<UInt256, PoolItem>,
    sorted: BTreeSet<PriorityKey>,
    revision: u64,
}

impl PoolIndex {
    pub(super) fn with_capacity(capacity: usize) -> Self {
        Self {
            transactions: FxHashMap::with_capacity_and_hasher(capacity, Default::default()),
            sorted: BTreeSet::new(),
            revision: 0,
        }
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    /// Advances `revision` so it is strictly greater than `floor`, preserving
    /// monotonicity across swaps with `unverified`.
    pub(super) fn bump_revision_past(&mut self, floor: u64) {
        self.revision = self.revision.max(floor).wrapping_add(1);
    }

    pub(super) fn len(&self) -> usize {
        self.transactions.len()
    }

    pub(super) fn sorted_len(&self) -> usize {
        self.sorted.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.transactions.is_empty()
    }

    pub(super) fn contains_key(&self, hash: &UInt256) -> bool {
        self.transactions.contains_key(hash)
    }

    pub(super) fn get(&self, hash: &UInt256) -> Option<&PoolItem> {
        self.transactions.get(hash)
    }

    pub(super) fn get_mut(&mut self, hash: &UInt256) -> Option<&mut PoolItem> {
        self.transactions.get_mut(hash)
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &UInt256> {
        self.transactions.keys()
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &PoolItem> {
        self.transactions.values()
    }

    pub(super) fn by_priority_descending(&self) -> impl Iterator<Item = &PoolItem> {
        self.sorted
            .iter()
            .rev()
            .filter_map(|key| self.transactions.get(&key.hash))
    }

    #[cfg(feature = "quarantine")]
    pub(super) fn by_priority_descending_before<'a>(
        &'a self,
        cursor: &'a PriorityKey,
    ) -> impl Iterator<Item = &'a PoolItem> {
        self.sorted
            .range((Unbounded, Excluded(cursor)))
            .rev()
            .filter_map(|key| self.transactions.get(&key.hash))
    }

    #[cfg(feature = "quarantine")]
    pub(super) fn by_priority_descending_from<'a>(
        &'a self,
        cursor: &'a PriorityKey,
    ) -> impl Iterator<Item = &'a PoolItem> {
        self.sorted
            .range((Included(cursor), Unbounded))
            .rev()
            .filter_map(|key| self.transactions.get(&key.hash))
    }

    pub(super) fn lowest_priority(&self) -> Option<PriorityKey> {
        self.sorted.first().copied()
    }

    pub(super) fn lowest(&self) -> Option<&PoolItem> {
        self.sorted
            .first()
            .and_then(|key| self.transactions.get(&key.hash))
    }

    pub(super) fn reserve(&mut self, additional: usize) {
        self.transactions.reserve(additional);
    }

    pub(super) fn insert(&mut self, hash: UInt256, item: PoolItem) -> bool {
        let key = item.priority;
        let replaced = self.transactions.insert(hash, item);
        self.revision = self.revision.wrapping_add(1);
        if let Some(previous) = replaced {
            self.sorted.remove(&previous.priority);
            self.sorted.insert(key);
            false
        } else {
            self.sorted.insert(key);
            true
        }
    }

    pub(super) fn remove(&mut self, hash: &UInt256) -> Option<PoolItem> {
        let item = self.transactions.remove(hash)?;
        self.sorted.remove(&item.priority);
        self.revision = self.revision.wrapping_add(1);
        Some(item)
    }

    pub(super) fn drain_by_priority(&mut self) -> Vec<PoolItem> {
        let sorted = std::mem::take(&mut self.sorted);
        let mut items = Vec::with_capacity(sorted.len().max(self.transactions.len()));

        for key in sorted {
            if let Some(item) = self.transactions.remove(&key.hash) {
                items.push(item);
            }
        }
        items.extend(self.transactions.drain().map(|(_, item)| item));
        if !items.is_empty() {
            self.revision = self.revision.wrapping_add(1);
        }
        items
    }

    pub(super) fn into_transactions(self) -> Vec<Transaction> {
        self.transactions
            .into_values()
            .map(|item| Arc::unwrap_or_clone(item.transaction))
            .collect()
    }
}
