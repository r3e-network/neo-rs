use super::{
    BLOCK_INDEX_REQUEST_BATCH, BLOCK_INDEX_WINDOW_MULTIPLIER, MAX_BLOCK_INDEX_BATCH,
    MAX_CONCURRENT_TASKS,
};
#[cfg(test)]
use crate::p2p::payloads::inv_payload::MAX_HASHES_COUNT;
use neo_primitives::UInt256;
use std::collections::HashMap;
use std::hash::Hash;

#[derive(Debug)]
pub(super) struct TaskCounter<K> {
    counts: HashMap<K, u32>,
}

impl<K> TaskCounter<K>
where
    K: Eq + Hash,
{
    pub(super) fn with_capacity(capacity: usize) -> Self {
        Self {
            counts: HashMap::with_capacity(capacity),
        }
    }

    pub(super) fn try_increment(&mut self, key: K) -> bool {
        let entry = self.counts.entry(key).or_insert(0);
        if *entry >= MAX_CONCURRENT_TASKS {
            return false;
        }
        *entry += 1;
        true
    }

    pub(super) fn decrement(&mut self, key: &K) {
        if let Some(entry) = self.counts.get_mut(key) {
            if *entry > 1 {
                *entry -= 1;
            } else {
                self.counts.remove(key);
            }
        }
    }

    /// Fully releases a task, mirroring C# `globalInvTasks.Remove(key)` /
    /// `globalIndexTasks.Remove(key)`.
    pub(super) fn remove(&mut self, key: &K) {
        self.counts.remove(key);
    }

    pub(super) fn count(&self, key: &K) -> u32 {
        self.counts.get(key).copied().unwrap_or(0)
    }

    pub(super) fn is_tracked(&self, key: &K) -> bool {
        self.count(key) > 0
    }

    pub(super) fn has_capacity_for(&self, key: &K) -> bool {
        self.count(key) < MAX_CONCURRENT_TASKS
    }

    pub(super) fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.counts.len()
    }

    pub(super) fn retain_tracked<F>(&mut self, mut keep: F)
    where
        F: FnMut(&K) -> bool,
    {
        self.counts.retain(|key, _| keep(key));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BlockIndexRequestPlan {
    pub(super) start_height: u32,
    pub(super) count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HeaderRequestPlan {
    pub(super) start_index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AvailableInventoryPlan {
    pub(super) stale: Vec<UInt256>,
    pub(super) scheduled: Vec<UInt256>,
}

pub(super) fn block_index_window_limit(current_height: u32) -> u32 {
    // Exclusive end. `current + 1 + lookahead` keeps exactly `lookahead` indexes
    // in the window; stopping one short used to hide behind the 10-batch cap
    // and made a 1,000-block window request only 999.
    current_height
        .saturating_add(1)
        .saturating_add(MAX_BLOCK_INDEX_BATCH.saturating_mul(BLOCK_INDEX_WINDOW_MULTIPLIER))
}

/// Lists, in ascending order, the free runs of the download window.
///
/// A height is free when `is_taken` says no session has requested it or is
/// holding its received block. Each run is contiguous, because
/// `GetBlockByIndex` asks for one range, and is capped at the per-request
/// batch; a longer free run continues with the next item.
pub(super) fn plan_block_index_runs<F>(
    current_height: u32,
    peer_height: u32,
    mut is_taken: F,
) -> impl Iterator<Item = BlockIndexRequestPlan>
where
    F: FnMut(u32) -> bool,
{
    let first = current_height.saturating_add(1);
    let limit_height = block_index_window_limit(current_height).min(peer_height.saturating_add(1));
    let mut cursor = first;
    std::iter::from_fn(move || {
        while cursor < limit_height && is_taken(cursor) {
            cursor = cursor.saturating_add(1);
        }
        if cursor >= limit_height {
            return None;
        }

        let start_height = cursor;
        while cursor < limit_height && !is_taken(cursor) {
            cursor = cursor.saturating_add(1);
        }

        let count = cursor - start_height;
        if count > BLOCK_INDEX_REQUEST_BATCH {
            cursor = start_height + BLOCK_INDEX_REQUEST_BATCH;
            return Some(BlockIndexRequestPlan {
                start_height,
                count: BLOCK_INDEX_REQUEST_BATCH,
            });
        }

        Some(BlockIndexRequestPlan {
            start_height,
            count,
        })
    })
}

pub(super) fn effective_header_height(header_cache_last: Option<u32>, ledger_highest: u32) -> u32 {
    header_cache_last
        .unwrap_or(ledger_highest)
        .max(ledger_highest)
}

pub(super) fn plan_header_request(
    header_height: u32,
    peer_height: u32,
    header_task_count: u32,
    peer_allows_retry: bool,
) -> Option<HeaderRequestPlan> {
    if header_height >= peer_height
        || header_task_count >= MAX_CONCURRENT_TASKS
        || !peer_allows_retry
    {
        return None;
    }

    Some(HeaderRequestPlan {
        start_index: header_height.saturating_add(1),
    })
}

pub(super) fn plan_available_inventory_tasks<I, F>(
    available_tasks: I,
    mut is_stale: F,
    global_inv_tasks: &TaskCounter<UInt256>,
) -> AvailableInventoryPlan
where
    I: IntoIterator<Item = UInt256>,
    F: FnMut(&UInt256) -> bool,
{
    let mut stale = Vec::new();
    let mut scheduled = Vec::new();

    for hash in available_tasks {
        if is_stale(&hash) {
            stale.push(hash);
            continue;
        }

        if global_inv_tasks.has_capacity_for(&hash) {
            scheduled.push(hash);
        }
    }

    AvailableInventoryPlan { stale, scheduled }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn task_counter_limits_and_removes_zero_entries() {
        let mut tasks = TaskCounter::with_capacity(4);
        let key = 42u32;

        assert!(tasks.try_increment(key));
        assert!(tasks.try_increment(key));
        assert!(tasks.try_increment(key));
        assert_eq!(tasks.count(&key), MAX_CONCURRENT_TASKS);
        assert!(!tasks.try_increment(key));

        tasks.decrement(&key);
        assert_eq!(tasks.count(&key), MAX_CONCURRENT_TASKS - 1);
        assert!(tasks.try_increment(key));
        assert_eq!(tasks.count(&key), MAX_CONCURRENT_TASKS);

        tasks.decrement(&key);
        tasks.decrement(&key);
        tasks.decrement(&key);
        assert!(!tasks.is_tracked(&key));

        tasks.decrement(&key);
        assert!(tasks.is_empty());
    }

    #[test]
    fn block_index_plan_skips_in_flight_heights_and_stops_before_next_gap() {
        let mut in_flight = TaskCounter::with_capacity(4);
        assert!(in_flight.try_increment(6));
        assert!(in_flight.try_increment(7));
        assert!(in_flight.try_increment(10));

        let plans: Vec<_> =
            plan_block_index_runs(5, 12, |index| in_flight.is_tracked(&index)).collect();

        assert_eq!(
            plans,
            vec![
                BlockIndexRequestPlan {
                    start_height: 8,
                    count: 2,
                },
                BlockIndexRequestPlan {
                    start_height: 11,
                    count: 2,
                },
            ]
        );
    }

    #[test]
    fn block_index_plan_respects_peer_and_protocol_batch_limits() {
        let in_flight = TaskCounter::with_capacity(0);

        let plan = plan_block_index_runs(0, 20_000, |index| in_flight.is_tracked(&index))
            .next()
            .expect("block request plan");

        assert_eq!(plan.start_height, 1);
        assert_eq!(plan.count, BLOCK_INDEX_REQUEST_BATCH);
        assert!(plan.count <= MAX_BLOCK_INDEX_BATCH);
        assert!(plan.count <= MAX_HASHES_COUNT as u32);
        assert!((plan.count as usize) < crate::p2p::TaskSession::MAX_RECEIVED_BLOCKS);
    }

    #[test]
    fn block_index_plan_covers_exactly_the_window_in_protocol_batches() {
        let nothing_tracked = |_| false;

        let plans: Vec<_> = plan_block_index_runs(0, u32::MAX, nothing_tracked).collect();

        assert_eq!(
            plans.iter().map(|plan| plan.count).sum::<u32>(),
            BLOCK_INDEX_WINDOW_MULTIPLIER * MAX_BLOCK_INDEX_BATCH
        );
        assert!(
            plans
                .iter()
                .all(|plan| plan.count == BLOCK_INDEX_REQUEST_BATCH)
        );
        assert!(
            plans
                .windows(2)
                .all(|pair| pair[0].start_height + pair[0].count == pair[1].start_height)
        );
    }

    #[test]
    fn block_index_plan_leaves_following_range_for_another_peer() {
        let mut in_flight = TaskCounter::with_capacity(BLOCK_INDEX_REQUEST_BATCH as usize);
        let first = plan_block_index_runs(0, 20_000, |index| in_flight.is_tracked(&index))
            .next()
            .expect("first request plan");
        for index in first.start_height..first.start_height + first.count {
            assert!(in_flight.try_increment(index));
        }

        let second = plan_block_index_runs(0, 20_000, |index| in_flight.is_tracked(&index))
            .next()
            .expect("second request plan");

        assert_eq!(first.start_height, 1);
        assert_eq!(second.start_height, first.start_height + first.count);
        assert_eq!(second.count, BLOCK_INDEX_REQUEST_BATCH);
    }

    #[test]
    fn block_index_plan_returns_none_when_window_is_already_full() {
        let mut in_flight = TaskCounter::with_capacity(10_000);
        for index in 1..=block_index_window_limit(0) {
            assert!(in_flight.try_increment(index));
        }

        assert!(
            plan_block_index_runs(0, 20_000, |index| in_flight.is_tracked(&index))
                .next()
                .is_none()
        );
    }

    #[test]
    fn block_index_plan_returns_none_for_a_peer_at_or_behind_our_height() {
        let nothing_tracked = |_| false;

        assert!(
            plan_block_index_runs(10, 10, nothing_tracked)
                .next()
                .is_none()
        );
        assert!(
            plan_block_index_runs(10, 4, nothing_tracked)
                .next()
                .is_none()
        );
    }

    #[test]
    fn effective_header_height_uses_highest_known_source() {
        assert_eq!(effective_header_height(None, 7), 7);
        assert_eq!(effective_header_height(Some(3), 7), 7);
        assert_eq!(effective_header_height(Some(11), 7), 11);
    }

    #[test]
    fn header_request_plan_requires_peer_ahead_retry_and_global_capacity() {
        assert_eq!(
            plan_header_request(7, 9, 0, true).map(|plan| plan.start_index),
            Some(8)
        );
        assert_eq!(
            plan_header_request(7, 9, MAX_CONCURRENT_TASKS - 1, true).map(|plan| plan.start_index),
            Some(8)
        );
        assert!(plan_header_request(7, 7, 0, true).is_none());
        assert!(plan_header_request(7, 9, MAX_CONCURRENT_TASKS, true).is_none());
        assert!(plan_header_request(7, 9, 0, false).is_none());
    }

    #[test]
    fn available_inventory_plan_removes_stale_and_schedules_under_capacity_hashes() {
        let a = UInt256::from([1u8; 32]);
        let stale = UInt256::from([2u8; 32]);
        let saturated = UInt256::from([3u8; 32]);
        let shared = UInt256::from([4u8; 32]);
        let mut global_inv_tasks = TaskCounter::with_capacity(4);
        for _ in 0..MAX_CONCURRENT_TASKS {
            assert!(global_inv_tasks.try_increment(saturated));
        }
        for _ in 0..MAX_CONCURRENT_TASKS - 1 {
            assert!(global_inv_tasks.try_increment(shared));
        }

        let plan = plan_available_inventory_tasks(
            [a, stale, saturated, shared],
            |hash| *hash == stale,
            &global_inv_tasks,
        );

        assert_eq!(
            plan.stale.into_iter().collect::<HashSet<_>>(),
            HashSet::from([stale])
        );
        assert_eq!(
            plan.scheduled.into_iter().collect::<HashSet<_>>(),
            HashSet::from([a, shared])
        );
    }
}
