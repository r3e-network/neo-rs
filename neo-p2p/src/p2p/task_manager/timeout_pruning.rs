use super::peer_commands::send_get_blocks_by_index;
use super::{
    BLOCK_INDEX_REDUNDANT_SPAN, BLOCK_INDEX_REQUEST_BATCH, FRONTIER_EXTRA_SOURCE_DELAY,
    FRONTIER_REDUNDANT_DELAY, TaskManager, UNRESPONSIVE_BACKOFF, UNRESPONSIVE_MAX_BACKOFF,
};
use crate::p2p::PeerId;
use std::time::Instant;

/// The first stretch of consecutive unclaimed heights of `run` that `free` accepts:
/// at most `limit` and never more than one protocol batch. Returns index bounds
/// `[start, end)` into `run` so callers only mark heights claimed once a send succeeds.
fn next_stretch(
    run: &[u32],
    claimed: &[bool],
    limit: u32,
    mut free: impl FnMut(u32) -> bool,
) -> Option<(usize, usize)> {
    let limit = limit.min(BLOCK_INDEX_REQUEST_BATCH) as usize;
    let start = (0..run.len()).find(|&position| !claimed[position] && free(run[position]))?;
    let mut end = start + 1;
    while end < run.len()
        && !claimed[end]
        && run[end] == run[end - 1] + 1
        && end - start < limit
        && free(run[end])
    {
        end += 1;
    }
    Some((start, end))
}

impl TaskManager {
    pub(super) fn prune_timeouts(&mut self) {
        let timeout = self.task_timeout;
        let answer_timeout = self.answer_timeout;
        let recover_frontier =
            self.last_persisted_at.elapsed() >= super::PERSISTENCE_FRONTIER_TIMEOUT;
        let frontier = self.last_seen_persisted_index.saturating_add(1);

        let persisted_height = self.last_seen_persisted_index;
        let blocks = self
            .tick
            .persisted_index
            .map_or(0, |previous| persisted_height.saturating_sub(previous));
        let blocks_per_sec = (blocks as f64 / self.timer_interval.as_secs_f64()).round() as u64;
        let request_latency_ms_avg = (self.tick.latency_count != 0)
            .then(|| self.tick.latency_sum.as_millis() / self.tick.latency_count as u128);
        let request_latency_ms_max =
            (self.tick.latency_count != 0).then_some(self.tick.latency_max.as_millis());
        // One line per second is useful while blocks are arriving in bulk,
        // noise for a node that only follows the tip.
        let bulk_sync = blocks >= 16 || self.global_index_tasks.len() >= 32;
        macro_rules! report_tick {
            ($level:ident) => {
                tracing::$level!(
                    target: "neo",
                    persisted_height,
                    blocks_per_sec,
                    request_latency_ms_avg,
                    request_latency_ms_max,
                    requests = self.tick.requests,
                    requested_heights = self.tick.requested_heights,
                    held_blocks = self
                        .sessions
                        .values()
                        .map(|entry| entry.session.received_block.len())
                        .sum::<usize>(),
                    global_index_tasks = self.global_index_tasks.len(),
                    global_inv_tasks = self.global_inv_tasks.len(),
                    header_tasks = self.global_inv_tasks.count(&super::HEADER_TASK_HASH),
                    sessions = self.sessions.len(),
                    "task_manager timer tick"
                )
            };
        }
        if bulk_sync {
            report_tick!(info);
        } else {
            report_tick!(debug);
        }
        self.tick = super::TickStats {
            persisted_index: Some(persisted_height),
            ..Default::default()
        };

        let peer_ids: Vec<PeerId> = self.sessions.keys().copied().collect();
        let mut request_cooldown = Vec::new();
        let mut dropped_blocks = Vec::new();
        for peer_id in &peer_ids {
            self.with_session_mut(*peer_id, |entry, this| {
                let expired = entry.session.prune_timed_out_inv_tasks(timeout);
                for hash in expired {
                    this.decrement_inv_task(&hash);
                }

                let expired_indexes = entry.session.prune_timed_out_index_tasks(timeout);
                let had_expired_indexes = !expired_indexes.is_empty();
                let expired_index_count = expired_indexes.len();
                let expired_first = expired_indexes.first().copied().unwrap_or_default();
                for index in expired_indexes {
                    if let Some(hash) = entry.session.remove_received_block(index) {
                        dropped_blocks.push((index, hash));
                        let _ = super::peer_commands::expect_repeat(&entry.peer, hash);
                    }
                    entry.session.record_timed_out_height(index);
                    this.decrement_index_task(index);
                }
                if had_expired_indexes {
                    tracing::debug!(
                        target: "neo::task_manager",
                        peer = %entry.peer.id(),
                        first_height = expired_first,
                        count = expired_index_count,
                        "block tasks timed out; the heights are free again"
                    );
                    // C# v3.11.2 OnTimer counts every timed-out block task
                    // (`BlockTaskTimeouts++`) so healthy peers are preferred on
                    // the next request round.
                    entry.session.note_block_task_timeouts(expired_index_count);
                    // Do not let a peer whose batch just expired immediately
                    // reclaim the whole window before healthy peers can take it.
                    request_cooldown.push(*peer_id);
                }

                // A peer that has delivered nothing while holding requests
                // has dropped them; waiting for TASK_TIMEOUT only kept heights
                // locked. It sits out a pause, so the lowest free heights go to
                // the peers that answer.
                let dropped = entry.session.unanswered_requests_timed_out(answer_timeout);
                if !dropped.is_empty() {
                    let (start, count) = dropped[0];
                    for (start, count) in dropped {
                        for index in start..start + count {
                            if entry.session.complete_index_task(index) {
                                if let Some(hash) = entry.session.remove_received_block(index) {
                                    dropped_blocks.push((index, hash));
                                    let _ = super::peer_commands::expect_repeat(&entry.peer, hash);
                                }
                                entry.session.record_timed_out_height(index);
                                this.decrement_index_task(index);
                            }
                        }
                    }
                    entry.session.note_block_task_timeouts(1);
                    request_cooldown.push(*peer_id);
                    let pause = entry
                        .session
                        .note_unanswered_timeout(UNRESPONSIVE_BACKOFF, UNRESPONSIVE_MAX_BACKOFF);
                    tracing::debug!(
                        target: "neo::task_manager",
                        peer = %entry.peer.id(),
                        start_height = start,
                        count,
                        pause_ms = pause.as_millis() as u64,
                        "peer fell silent with block requests; the heights are free again"
                    );
                }

                entry
                    .session
                    .retain_received_blocks_after(this.last_seen_persisted_index);
                entry.session.note_tick();
                tracing::debug!(
                    target: "neo::task_manager",
                    peer = %entry.peer.id(),
                    peer_height = entry.session.last_block_index,
                    tasks = entry.session.index_tasks.len(),
                    held = entry.session.received_block.len(),
                    queued = entry.session.queued_request_count(),
                    paused = entry.session.is_unresponsive(),
                    received = entry.session.blocks_received,
                    rate = entry.session.stream_rate(),
                    timeouts = entry.session.block_task_timeouts,
                    owed = entry.session.unreceived_heights(),
                    owed_s = entry.session.drain_seconds(),
                    stream_gap_ms = entry.session.stream_gap_ms(),
                    dead_gap_ms = entry.session.dead_gap_ms(),
                    silence_ms = entry
                        .session
                        .block_silence()
                        .map(|silence| silence.as_millis() as u64),
                    "peer download state"
                );
            });
        }
        self.forget_unheld_hashes(&dropped_blocks);
        let ordered = self.ordered_sessions();
        if recover_frontier && !ordered.is_empty() {
            self.recover_persistence_frontier(frontier, &ordered);
        }
        let hedge_order = self.hedge_sessions();
        self.reinforce_stalled_frontier_requests(frontier, &hedge_order);
        for peer_id in &ordered {
            if !request_cooldown.contains(peer_id) {
                self.request_tasks_for_peer(*peer_id);
            }
        }
    }

    /// Sessions in the order they should be asked next.
    ///
    /// Peers that sit out a pause come last. Then peers with fewer requests
    /// waiting, and peers with fewer timed-out block tasks, as in C# v3.11.2
    /// `OnTimer`. Among equals, the peer that answers soonest comes first:
    /// the one whose queue takes the least time at its own pace, not the one
    /// that owes the fewest heights. The lowest free heights go down this
    /// list, so they are the next thing each peer sends.
    pub(super) fn ordered_sessions(&self) -> Vec<PeerId> {
        let mut ordered: Vec<(PeerId, bool, usize, u32, u64, usize)> = self
            .sessions
            .iter()
            .map(|(peer_id, entry)| {
                let session = &entry.session;
                (
                    *peer_id,
                    session.is_unresponsive(),
                    session.queued_request_count(),
                    session.block_task_timeouts,
                    (session.drain_seconds() * 1000.0).round() as u64,
                    session.unreceived_heights(),
                )
            })
            .collect();
        ordered.sort_by_key(|(peer_id, paused, queued, timeouts, owed_s, owed)| {
            (*paused, *queued, *timeouts, *owed_s, *owed, *peer_id)
        });
        ordered
            .into_iter()
            .map(|(peer_id, _, _, _, _, _)| peer_id)
            .collect()
    }

    /// Sessions in the order a stalled frontier run should be hedged with.
    ///
    /// A reference peer answers strictly in the order asked, so the run comes
    /// back as soon as the peer has delivered the heights it was asked for
    /// earlier: the peer whose queue drains first comes first, whatever the
    /// number of heights or requests it holds. The request limit of the regular
    /// rounds does not apply, because nothing is persisted while the frontier
    /// waits.
    pub(super) fn hedge_sessions(&self) -> Vec<PeerId> {
        let mut ordered: Vec<(PeerId, bool, u64, usize, u32)> = self
            .sessions
            .iter()
            .map(|(peer_id, entry)| {
                let session = &entry.session;
                (
                    *peer_id,
                    session.is_unresponsive(),
                    (session.drain_seconds() * 1000.0).round() as u64,
                    session.unreceived_heights(),
                    session.block_task_timeouts,
                )
            })
            .collect();
        ordered.sort_by_key(|(peer_id, paused, owed_s, owed, timeouts)| {
            (*paused, *owed_s, *owed, *timeouts, *peer_id)
        });
        ordered
            .into_iter()
            .map(|(peer_id, _, _, _, _)| peer_id)
            .collect()
    }

    /// Re-opens the frontier immediately on autonomous SRE stall-recovery request.
    pub(super) fn recover_stalled_sync(&mut self) {
        let Some(context) = self.system.clone() else {
            return;
        };
        let frontier = context.current_block_index().saturating_add(1);
        for entry in self.sessions.values_mut() {
            entry.session.clear_unresponsive();
        }
        let ordered = self.ordered_sessions();
        if !ordered.is_empty() {
            self.recover_persistence_frontier(frontier, &ordered);
        }
    }

    /// Re-opens the frontier after persistence stalled for
    /// `PERSISTENCE_FRONTIER_TIMEOUT`.
    ///
    /// The next block was received but the blockchain no longer holds it, so
    /// the cached copies are dropped together with the requests that have not
    /// been answered for that long. The height is then asked again from the
    /// peers with the shortest queues, within the global redundancy limit.
    pub(super) fn recover_persistence_frontier(&mut self, frontier: u32, ordered: &[PeerId]) {
        tracing::warn!(
            target: "neo",
            persisted_height = self.last_seen_persisted_index,
            retry_height = frontier,
            "recovering stalled persistence frontier"
        );
        self.last_persisted_at = Instant::now();
        let recover_end = frontier.saturating_add(BLOCK_INDEX_REQUEST_BATCH);
        let mut recovered_heights = Vec::new();
        for h in frontier..recover_end {
            // Only skip when global slots are full AND none of the active sessions
            // holds an index task we can clear to reclaim capacity.
            if !self.global_index_tasks.has_capacity_for(&h)
                && !ordered.iter().any(|peer_id| {
                    self.sessions
                        .get(peer_id)
                        .is_some_and(|e| e.session.index_tasks.contains_key(&h))
                })
            {
                if h == frontier {
                    return;
                }
                break;
            }
            let mut touched = false;
            for &peer_id in ordered {
                self.with_session_mut(peer_id, |entry, this| {
                    entry.session.note_height_supplied(h);
                    if let Some(hash) = entry.session.remove_received_block(h) {
                        this.forget_hash(&hash);
                        let _ = super::peer_commands::expect_repeat(&entry.peer, hash);
                        touched = true;
                        tracing::debug!(
                            target: "neo::task_manager",
                            peer = %entry.peer.id(),
                            height = h,
                            "dropping frontier block the blockchain did not persist"
                        );
                    }
                    if entry.session.complete_index_task(h) {
                        touched = true;
                        this.decrement_index_task(h);
                    }
                });
            }
            if h == frontier || touched {
                recovered_heights.push(h);
            } else {
                break;
            }
        }
        let recover_count = recovered_heights
            .len()
            .clamp(1, BLOCK_INDEX_REQUEST_BATCH as usize) as u32;
        let mut evicted_dropped = Vec::new();
        for &peer_id in ordered {
            if !self.global_index_tasks.has_capacity_for(&frontier) {
                break;
            }
            self.with_session_mut(peer_id, |entry, this| {
                let session = &mut entry.session;
                if session.index_tasks.contains_key(&frontier)
                    || session.is_unresponsive()
                    || session.last_block_index < frontier
                {
                    return;
                }
                let available = session
                    .last_block_index
                    .saturating_sub(frontier)
                    .saturating_add(1);
                let count = recover_count.min(available);
                let mut granted = 0u32;
                for offset in 0..count {
                    let h = frontier.saturating_add(offset);
                    if session.index_tasks.contains_key(&h)
                        || !this.global_index_tasks.has_capacity_for(&h)
                    {
                        break;
                    }
                    session.reserve_received_block_slot_for(h);
                    evicted_dropped.extend(Self::release_evicted_received(
                        &entry.peer,
                        session,
                        this,
                    ));
                    if !this.increment_index_task(h) {
                        break;
                    }
                    session.register_index_task(h);
                    granted += 1;
                }
                if granted == 0 {
                    return;
                }
                let granted_i16 = i16::try_from(granted).unwrap_or(i16::MAX);
                match send_get_blocks_by_index(&entry.peer, frontier, granted_i16) {
                    Ok(()) => {
                        session.note_index_request(frontier, granted);
                        this.tick.requests += 1;
                        this.tick.requested_heights += granted;
                        tracing::debug!(
                            target: "neo::task_manager",
                            peer = %entry.peer.id(),
                            height = frontier,
                            count = granted,
                            "asking for the stalled persistence frontier"
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            target: "neo",
                            peer = %entry.peer.id(),
                            retry_height = frontier,
                            count = granted,
                            %error,
                            "failed to directly retry persistence frontier"
                        );
                        for offset in 0..granted {
                            let h = frontier.saturating_add(offset);
                            this.decrement_index_task(h);
                            session.complete_index_task(h);
                        }
                    }
                }
            });
        }
        self.forget_unheld_hashes(&evicted_dropped);
    }

    /// Asks other peers for the frontier heights whose requests have been
    /// waiting for longer than `FRONTIER_REDUNDANT_DELAY`.
    ///
    /// Nothing is persisted while the next height is missing, so every other
    /// download is wasted until it arrives. Such a height gets one more
    /// source per tick, a second after `FRONTIER_REDUNDANT_DELAY` and a third
    /// after `FRONTIER_EXTRA_SOURCE_DELAY`. The stalled heights are requested
    /// as runs of consecutive heights, and a run is shared out: every peer
    /// that can be asked gets a slice, as long as the run divided by their
    /// number. What a peer uploads is the scarce resource, and a run of large
    /// blocks held by one connection took minutes while the other peers idled.
    /// The peers that answer soonest are asked first (see
    /// [`Self::hedge_sessions`]); a source of a height is never asked for it
    /// again. The request limit of the regular rounds does not hold a hedge
    /// back: nothing is persisted while the frontier waits. A peer gets at
    /// most one hedge per tick, and a peer that sits out a pause none. Only the
    /// range behind a missing frontier is covered, so a chain that advances
    /// spends nothing on it.
    pub(super) fn reinforce_stalled_frontier_requests(
        &mut self,
        frontier: u32,
        hedge_order: &[PeerId],
    ) {
        if !self.height_is_stalled(frontier) {
            return;
        }

        let redundant_end = frontier.saturating_add(BLOCK_INDEX_REDUNDANT_SPAN);
        let stalled: Vec<u32> = (frontier..redundant_end)
            .filter(|height| self.height_is_stalled(*height))
            .collect();

        let mut hedged: Vec<PeerId> = Vec::new();
        let mut position = 0;
        while position < stalled.len() {
            let start = stalled[position];
            let mut end = position + 1;
            while end < stalled.len()
                && stalled[end] == stalled[end - 1] + 1
                && stalled[end] - start < BLOCK_INDEX_REQUEST_BATCH
            {
                end += 1;
            }
            let run = &stalled[position..end];
            let waited_ms = self
                .sessions
                .values()
                .filter_map(|entry| entry.session.index_tasks.get(&start))
                .map(|requested_at| requested_at.elapsed().as_millis() as u64)
                .max()
                .unwrap_or_default();
            position = end;

            let takers = hedge_order
                .iter()
                .filter(|peer_id| {
                    !hedged.contains(peer_id)
                        && self.sessions.get(peer_id).is_some_and(|entry| {
                            !entry.session.is_unresponsive()
                                && run.iter().any(|&height| {
                                    height <= entry.session.last_block_index
                                        && !entry.session.index_tasks.contains_key(&height)
                                })
                        })
                })
                .count();
            let slice = (run.len() as u32).div_ceil(takers.max(1) as u32);
            let mut claimed = vec![false; run.len()];
            for &peer_id in hedge_order {
                if claimed.iter().all(|&taken| taken) {
                    break;
                }
                if hedged.contains(&peer_id) {
                    continue;
                }
                self.with_session_mut(peer_id, |entry, this| {
                    if entry.session.is_unresponsive() {
                        return;
                    }
                    let Some((start_idx, end_idx)) = next_stretch(run, &claimed, slice, |height| {
                        height <= entry.session.last_block_index
                            && !entry.session.index_tasks.contains_key(&height)
                    }) else {
                        return;
                    };
                    let start = run[start_idx];
                    let count = (end_idx - start_idx) as u32;
                    for height in start..start + count {
                        if !this.increment_index_task(height) {
                            for granted in start..height {
                                this.decrement_index_task(granted);
                            }
                            return;
                        }
                    }
                    for height in start..start + count {
                        entry.session.register_index_task(height);
                    }
                    match send_get_blocks_by_index(&entry.peer, start, count as i16) {
                        Ok(()) => {
                            claimed[start_idx..end_idx].fill(true);
                            entry.session.note_index_request(start, count);
                            this.tick.requests += 1;
                            this.tick.requested_heights += count;
                            hedged.push(peer_id);
                            tracing::debug!(
                                target: "neo::task_manager",
                                peer = %entry.peer.id(),
                                start_height = start,
                                count,
                                waited_ms,
                                owed = entry.session.unreceived_heights(),
                                owed_s = entry.session.drain_seconds(),
                                "asking another peer for a stalled frontier run"
                            );
                        }
                        Err(error) => {
                            tracing::debug!(
                                target: "neo::task_manager",
                                peer = %entry.peer.id(),
                                start_height = start,
                                count,
                                %error,
                                "failed to ask another peer for a stalled frontier run"
                            );
                            for height in start..start + count {
                                this.decrement_index_task(height);
                                entry.session.complete_index_task(height);
                            }
                        }
                    }
                });
            }
        }
    }

    /// Whether the chain waits for `height` although every peer asked for it
    /// has had the request for long enough: `FRONTIER_REDUNDANT_DELAY` until
    /// it has a second source, `FRONTIER_EXTRA_SOURCE_DELAY` beyond.
    ///
    /// The block must not be held (it then waits for persistence), at least
    /// one peer must have been asked for it (a free height is a request
    /// round's business) and there must be room for one more source: a height
    /// is never requested from more peers at once than `MAX_CONCURRENT_TASKS`.
    ///
    /// The age of the request is the signal, not the peer's activity: a peer
    /// answers strictly in the order asked, so it can deliver later heights
    /// at full speed while this one waits behind its whole queue.
    fn height_is_stalled(&self, height: u32) -> bool {
        if !self.global_index_tasks.has_capacity_for(&height) {
            return false;
        }
        if self
            .sessions
            .values()
            .any(|entry| entry.session.received_block.contains_key(&height))
        {
            return false;
        }
        let delay = if self.global_index_tasks.count(&height) < 2 {
            FRONTIER_REDUNDANT_DELAY
        } else {
            FRONTIER_EXTRA_SOURCE_DELAY
        };
        let mut requested_at = self
            .sessions
            .values()
            .filter_map(|entry| entry.session.index_tasks.get(&height));
        let Some(first) = requested_at.next() else {
            return false;
        };
        let waited_long_enough = |at: &Instant| at.elapsed() >= delay;
        waited_long_enough(first) && requested_at.all(waited_long_enough)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        BLOCK_INDEX_REDUNDANT_SPAN, BLOCK_INDEX_URGENT_SPAN, FRONTIER_REDUNDANT_DELAY,
    };

    // The reinforcement covers less than the urgent span: outside it a request
    // round already prefers the peers with the shortest queues.
    #[test]
    fn redundant_span_stays_inside_the_urgent_span() {
        const {
            assert!(BLOCK_INDEX_REDUNDANT_SPAN <= BLOCK_INDEX_URGENT_SPAN);
            assert!(FRONTIER_REDUNDANT_DELAY.as_secs() < 5);
        }
    }
}
