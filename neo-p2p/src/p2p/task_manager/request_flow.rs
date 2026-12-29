use super::peer_commands::{send_get_blocks_by_index, send_get_data_groups, send_get_headers};
use super::scheduling::{
    AvailableInventoryPlan, BlockIndexRequestPlan, block_index_window_limit,
    effective_header_height, plan_available_inventory_tasks, plan_block_index_runs,
    plan_header_request,
};
use super::{
    BLOCK_INDEX_MAX_QUEUED_REQUESTS, BLOCK_INDEX_MIN_PIPELINE, BLOCK_INDEX_MIN_REQUEST_RUN,
    BLOCK_INDEX_PEER_PIPELINE, BLOCK_INDEX_PIPELINE_SECONDS, BLOCK_INDEX_URGENT_SPAN,
    HEADER_TASK_HASH, SessionEntry, TaskManager, request_mempool_once,
};
use crate::p2p::{
    PeerId, PeerRef,
    payloads::{
        InventoryType,
        inv_payload::{InvPayload, MAX_HASHES_COUNT},
    },
    sessions::TaskSession,
};
use neo_primitives::UInt256;
use std::sync::Arc;
use tracing::{trace, warn};

impl TaskManager {
    /// Schedules inventory-data requests for `hashes` on the session and sends
    /// the grouped fetch to `peer` when anything was scheduled. Returns
    /// `true` when at least one hash was newly scheduled.
    pub(super) fn schedule_inv_requests(
        &mut self,
        entry: &mut SessionEntry,
        peer: &PeerRef,
        hashes: &[UInt256],
        inventory_type: InventoryType,
        failure_message: &'static str,
    ) -> bool {
        let mut scheduled = Vec::with_capacity(hashes.len());
        for &hash in hashes {
            if entry.session.has_too_many_tasks() {
                break;
            }
            if entry.session.inv_tasks.contains_key(&hash) {
                continue;
            }
            if self.increment_inv_task(hash) {
                entry.session.register_inv_task(hash);
                scheduled.push(hash);
            }
        }

        let scheduled_any = !scheduled.is_empty();
        if scheduled_any {
            send_get_data_groups(peer, inventory_type, scheduled, failure_message);
        }
        scheduled_any
    }

    pub(super) fn request_tasks_for_peer(&mut self, peer_id: PeerId) {
        self.with_session_mut(peer_id, |entry, this| {
            this.request_tasks_entry(entry);
        });
    }

    pub(super) fn request_tasks_all(&mut self) {
        let peer_ids: Vec<PeerId> = self.sessions.keys().copied().collect();
        for peer_id in peer_ids {
            self.with_session_mut(peer_id, |entry, this| {
                this.request_tasks_entry(entry);
            });
        }
    }

    pub(super) fn request_tasks_entry(&mut self, entry: &mut SessionEntry) {
        if entry.session.has_too_many_tasks() {
            return;
        }

        let Some(context) = &self.system else {
            return;
        };
        let system = Arc::clone(context);

        let peer = entry.peer.clone();
        let session = &mut entry.session;

        let current_height = system
            .current_block_index()
            .max(self.last_seen_persisted_index);

        trace!(
            target: "neo::task_manager",
            peer = %peer.id(),
            current_height = current_height,
            peer_height = session.last_block_index,
            available_tasks = session.available_tasks.len(),
            inv_tasks = session.inv_tasks.len(),
            index_tasks = session.index_tasks.len(),
            "requesting tasks from peer"
        );

        if !session.available_tasks.is_empty() {
            // C# v3.11.2 RequestTasks: `session.AvailableTasks.Remove(session.InvTasks)`
            // — a hash already in flight on this session must not be re-requested
            // from it while the first request is still pending.
            let in_flight: Vec<UInt256> = session.inv_tasks.keys().copied().collect();
            for hash in in_flight {
                session.available_tasks.remove(&hash);
            }

            let available_plan = plan_available_inventory_tasks(
                session.available_tasks.iter().copied(),
                |hash| self.known_hashes.contains(hash) || system.contains_block(hash),
                &self.global_inv_tasks,
            );
            let AvailableInventoryPlan {
                stale,
                scheduled: candidates,
            } = available_plan;
            for hash in stale {
                session.available_tasks.remove(&hash);
            }

            let mut scheduled = Vec::with_capacity(candidates.len());
            let mut to_remove = Vec::with_capacity(candidates.len());
            for hash in candidates {
                if session.has_too_many_tasks() {
                    break;
                }
                if self.increment_inv_task(hash) {
                    session.register_inv_task(hash);
                    scheduled.push(hash);
                    to_remove.push(hash);
                }
            }
            for hash in to_remove {
                session.available_tasks.remove(&hash);
            }

            if !scheduled.is_empty() {
                send_get_data_groups(
                    &peer,
                    InventoryType::Block,
                    scheduled,
                    "failed to request available tasks from peer",
                );
                return;
            }
        }

        let header_height =
            effective_header_height(system.header_tip_index(), system.highest_header_index());
        let header_request_start = header_height.saturating_add(1);
        let header_task_count = self.global_inv_tasks.count(&HEADER_TASK_HASH);
        let header_request = system
            .can_accept_header_batch()
            .then(|| {
                plan_header_request(
                    header_height,
                    session.last_block_index,
                    header_task_count,
                    session.should_request_headers(header_request_start, self.task_timeout),
                )
            })
            .flatten();
        // C# v3.11.2: `!session.InvTasks.ContainsKey(HeaderTaskHash)` — a
        // session never re-requests headers while its own request is pending.
        if let Some(header_request) = header_request
            .filter(|_| !session.inv_tasks.contains_key(&HEADER_TASK_HASH))
            .filter(|_| self.increment_inv_task(HEADER_TASK_HASH))
        {
            session.register_inv_task(HEADER_TASK_HASH);
            session.record_header_request(header_request.start_index);
            if let Err(error) = send_get_headers(&peer, header_request.start_index) {
                warn!(
                    target: "neo",
                    peer = %peer.id(),
                    %error,
                    "failed to request headers from peer"
                );
                self.decrement_inv_task(&HEADER_TASK_HASH);
                session.complete_inv_task(&HEADER_TASK_HASH);
            }
            // Do NOT return here: fast sync pipelines block requests alongside
            // header fetches so block download is not starved by long header sync.
        }

        // A peer that fell silent sits out its pause, and a peer keeps at most
        // `BLOCK_INDEX_MAX_QUEUED_REQUESTS` requests: it answers in order, so a
        // longer queue only delays each answer behind the ones before it.
        if session.is_unresponsive()
            || session.queued_request_count() >= BLOCK_INDEX_MAX_QUEUED_REQUESTS
        {
            if !system.is_fast_sync_mode()
                && session.last_block_index <= current_height.saturating_add(64)
            {
                request_mempool_once(&peer, session);
            }
            return;
        }

        // A full buffer of later blocks must not pin the next height. Drop the
        // highest retained block so this peer can be asked for the persist
        // frontier again; otherwise the index tasks time out and are never
        // replaced.
        let next_height = current_height.saturating_add(1);
        let buffer_can_take_next = session.reserve_received_block_slot_for(next_height);
        let evicted_dropped = Self::release_evicted_received(&peer, session, self);
        self.forget_unheld_hashes(&evicted_dropped);
        // Requested heights stay tracked until the block is persisted, so this
        // covers completed downloads waiting in `received_block` as well. A
        // fast peer cannot keep replacing its completed tasks and monopolize
        // the whole global window. What a peer may owe is a few seconds of work
        // at its own pace, so that a height it is asked for is answered soon
        // whatever else it was asked for first. A full pipeline still leaves
        // room for the heights that shield the frontier: they are bounded by
        // the span, and a peer busy with later blocks must be able to fill a
        // frontier hole.
        let span_end = next_height.saturating_add(BLOCK_INDEX_URGENT_SPAN);
        let pressure = self.memory_pressure.current_level();
        let effective_peer_pipeline =
            pressure.scale_capacity(BLOCK_INDEX_PEER_PIPELINE, BLOCK_INDEX_MIN_PIPELINE);
        let pipeline_remaining = session
            .pipeline_capacity(
                BLOCK_INDEX_PIPELINE_SECONDS,
                BLOCK_INDEX_MIN_PIPELINE,
                effective_peer_pipeline,
            )
            .saturating_sub(session.index_tasks.len() as u32);
        if current_height < session.last_block_index && buffer_can_take_next {
            let nothing_in_flight = self.global_index_tasks.is_empty();
            // Only a peer with room for a worth-while run scans past the span.
            // Anything deeper would be shorter than the minimum anyway, and
            // this keeps the cost of the per-persistence request round
            // independent of the window size.
            let pipeline_full = pipeline_remaining < BLOCK_INDEX_MIN_REQUEST_RUN
                || !pressure.allows_speculative_prefetch();
            let scan_height = if pipeline_full {
                span_end.saturating_sub(1)
            } else {
                session.last_block_index
            };
            let runs = plan_block_index_runs(current_height, scan_height, |index| {
                self.global_index_tasks.is_tracked(&index)
                    || (index > next_height && self.deferred_block_heights.contains(&index))
            });

            // Persistence frees one window slot per block. Asking for each slot
            // as it frees makes every block its own round trip; wait until a
            // run worth a request has accumulated instead. With nothing in
            // flight, or when the free height is about to become the frontier,
            // any length is worth asking for. A peer with a full pipeline
            // only asks inside the span, whatever the number of free heights
            // there: they are the holes that block the whole chain.
            let min_run = if nothing_in_flight {
                1
            } else {
                BLOCK_INDEX_MIN_REQUEST_RUN
            };
            let mut remaining = pipeline_remaining;
            let mut requests = Vec::new();
            let mut first_run_start: Option<u32> = None;
            // Peers answer in the order asked, so the next height to persist is
            // always the lowest one requested. Every round hands a peer the
            // lowest free heights it can take, and the heights are marked as
            // taken at once, so consecutive peers of a round get consecutive
            // runs and the frontier advances at their combined speed.
            for run in runs {
                if first_run_start.is_none() {
                    first_run_start = Some(run.start_height);
                }
                let shields_frontier = run.start_height < span_end;
                if !shields_frontier && remaining < min_run {
                    break;
                }
                if run.count < min_run && !shields_frontier {
                    continue;
                }
                let outside_pipeline = shields_frontier && pipeline_full;
                let count = if outside_pipeline {
                    run.count
                } else {
                    run.count.min(remaining)
                };
                // A peer's last free slots must not split a run that another
                // peer is about to take as a whole. Only the next height
                // itself is worth a short cut: it blocks the chain; any other
                // waits for more free heights.
                if count < run.count && count < min_run && run.start_height != next_height {
                    continue;
                }
                requests.push(BlockIndexRequestPlan {
                    start_height: run.start_height,
                    count,
                });
                if !outside_pipeline {
                    remaining -= count;
                }
            }

            if nothing_in_flight {
                tracing::debug!(
                    target: "neo::task_manager",
                    peer = %peer.id(),
                    start_height = first_run_start.unwrap_or(next_height),
                    limit_height = block_index_window_limit(current_height),
                    peer_height = session.last_block_index,
                    current_height = current_height,
                    "block index request - pipeline empty"
                );
            }

            let mut sent_requests = 0u32;
            let mut granted_heights = Vec::new();
            for request in requests {
                let mut granted = 0u32;
                for offset in 0..request.count {
                    let index = request.start_height + offset;
                    if self.increment_index_task(index) {
                        session.register_index_task(index);
                        granted += 1;
                    }
                }
                if granted == 0 {
                    continue;
                }

                match send_get_blocks_by_index(&peer, request.start_height, granted as i16) {
                    Ok(()) => {
                        sent_requests += 1;
                        granted_heights
                            .extend(request.start_height..request.start_height + granted);
                        // The next request is sent by the round that follows
                        // the first block of this one, within the queue limit.
                        session.note_index_request(request.start_height, granted);
                        tracing::debug!(
                            target: "neo::task_manager",
                            peer = %peer.id(),
                            start_height = request.start_height,
                            count = granted,
                            peer_height = session.last_block_index,
                            current_height = current_height,
                            "requesting blocks by index"
                        );
                        break;
                    }
                    Err(error) => {
                        warn!(
                            target: "neo",
                            peer = %peer.id(),
                            %error,
                            "failed to request blocks by index from peer"
                        );
                        for offset in 0..granted {
                            let index = request.start_height + offset;
                            self.decrement_index_task(index);
                            session.complete_index_task(index);
                        }
                        // A closed peer mailbox fails every send alike.
                        break;
                    }
                }
            }

            self.tick.requests += sent_requests;
            self.tick.requested_heights += granted_heights.len() as u32;
            if sent_requests > 0 {
                return;
            }
        }

        if !system.is_fast_sync_mode()
            && session.last_block_index <= current_height.saturating_add(64)
        {
            request_mempool_once(&peer, session);
        }
    }

    pub(super) fn with_session_mut<F>(&mut self, peer_id: PeerId, mut f: F)
    where
        F: FnMut(&mut SessionEntry, &mut TaskManager),
    {
        if let Some(mut entry) = self.sessions.remove(&peer_id) {
            f(&mut entry, self);
            self.sessions.insert(peer_id, entry);
        }
    }

    pub(super) fn on_headers(&mut self, peer: &PeerRef) {
        let peer_id = peer.id();
        if !self.sessions.contains_key(&peer_id) {
            trace!(target: "neo", peer = %peer_id, "ignoring headers from unknown session");
            return;
        }

        self.with_session_mut(peer_id, |entry, this| {
            if entry.session.complete_inv_task(&HEADER_TASK_HASH) {
                this.decrement_inv_task(&HEADER_TASK_HASH);
            }
            this.request_tasks_entry(entry);
        });
    }

    pub(super) fn on_new_tasks(&mut self, peer: &PeerRef, payload: InvPayload) {
        let peer_id = peer.id();
        if payload.is_empty() {
            return;
        }

        if !self.sessions.contains_key(&peer_id) {
            trace!(target: "neo", peer = %peer_id, "ignoring NewTasks from unknown session");
            return;
        }

        let Some(context) = &self.system else {
            return;
        };
        let system = Arc::clone(context);

        let current_height = system
            .current_block_index()
            .max(self.last_seen_persisted_index);
        let header_height =
            effective_header_height(system.header_tip_index(), system.highest_header_index());

        let inventory_type = payload.inventory_type;
        let hashes = payload.hashes.clone();
        let peer_ref = peer.clone();
        self.with_session_mut(peer_id, move |entry, this| {
            if current_height < header_height
                && (inventory_type == InventoryType::Transaction
                    || (inventory_type == InventoryType::Block
                        && current_height
                            < entry
                                .session
                                .last_block_index
                                .saturating_sub(MAX_HASHES_COUNT as u32)))
            {
                this.request_tasks_entry(entry);
                return;
            }

            let mut pending = Vec::with_capacity(hashes.len());
            for hash in hashes.iter().copied() {
                if this.is_known_hash(&hash) {
                    continue;
                }

                // C# v3.11.2 OnNewTasks: `AvailableTasks.UnionWith(hashes.Where(p
                // => globalInvTasks.ContainsKey(p) && !session.InvTasks.ContainsKey(p)))`.
                if inventory_type == InventoryType::Block
                    && this.global_inv_tasks.is_tracked(&hash)
                    && !entry.session.inv_tasks.contains_key(&hash)
                    && entry.session.available_tasks.len() < TaskSession::MAX_PENDING_TASKS
                {
                    entry.session.available_tasks.insert(hash);
                }

                if this.global_inv_tasks.is_tracked(&hash) {
                    continue;
                }

                pending.push(hash);
            }

            if pending.is_empty() {
                this.request_tasks_entry(entry);
                return;
            }

            if !this.schedule_inv_requests(
                entry,
                &peer_ref,
                &pending,
                inventory_type,
                "failed to request inventory data from peer",
            ) {
                this.request_tasks_entry(entry);
            }
        });

        self.request_tasks_for_peer(peer_id);
    }
}
