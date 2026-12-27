//! Dual-lane parallel feature replay for offline `.acc` import.
//!
//! While Lane 0 advances the canonical chain store and MPT `StateService` at
//! full fast-path speed (`EmptyBatchFastState`, `SimpleTxFastState`,
//! `StateRootBatchSession` / async Stage-B, Block-STM), this coordinator pins
//! an immutable MVCC `base_snapshot` before each range chunk `[start..=end]`,
//! dispatches chunks to a bounded pool of worker threads, and commits the
//! resulting `ApplicationLogs`, `TokensTracker`, and `StateReads` outputs in
//! strict ascending `range_idx` order on a single ordered committer thread.
//!
//! Correctness invariants:
//! - Each worker runs against a private [`neo_storage::persistence::RangeOverlayStore`]
//!   with `store_token() == 0` (isolating all process-wide MVCC-epoch caches).
//! - Non-empty blocks execute canonically (`ExecutionMode::Canonical`) with
//!   NeoGo-aligned `state_reads` capture; empty blocks execute via
//!   `EmptyBatchFastState` with exact synthesized receipts and `reads: []`.
//! - `TokensTracker` writes only absolute post-block balances (never reading
//!   its own DB) plus per-block disjoint history keys, so coalescing deltas in
//!   [`DeltaRecordingStore`] and committing ranges in ascending order is
//!   byte-for-byte identical to serial execution.
//! - Every worker drops its `base_snapshot` immediately after executing its
//!   range, bounding MDBX MVCC reader slots and dirty copy-on-write pages.

use super::env::{
    import_parallel_replay_from_env, import_replay_max_blocks_from_env,
    import_replay_max_txs_from_env, import_replay_workers_from_env,
};
use anyhow::{Result, bail};
use neo_primitives::UInt256;
use neo_protocol::payloads::block::Block;
use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_rpc_server::tokens_tracker::{TokensTracker, TokensTrackerService};
use neo_storage::persistence::{DeltaRecordingStore, Store, StoreSnapshot};
use neo_system::{NeoSystem, NonStateHandlersSuspendGuard};
use parking_lot::{Condvar, Mutex};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::thread::JoinHandle;
use tracing::info;

struct ReplayJob {
    range_idx: u64,
    start_height: u32,
    end_height: u32,
    end_hash: UInt256,
    base_snapshot: Arc<dyn StoreSnapshot>,
    blocks: Vec<Arc<Block>>,
}

struct ReplayResult {
    range_idx: u64,
    start_height: u32,
    end_height: u32,
    end_hash: UInt256,
    log_records: Vec<(Vec<u8>, Vec<u8>)>,
    tracker_deltas: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    state_reads_non_empty: Vec<(u32, Vec<(Vec<u8>, Vec<u8>)>)>,
}

struct PendingRange {
    range_idx: u64,
    start_height: u32,
    base_snapshot: Arc<dyn StoreSnapshot>,
    blocks: Vec<Arc<Block>>,
    tx_count: usize,
}

struct SharedState {
    work_queue: VecDeque<ReplayJob>,
    commit_queue: VecDeque<ReplayResult>,
    in_flight: usize,
    max_in_flight: usize,
    next_commit_idx: u64,
    committed_height: Option<u32>,
    work_closed: bool,
    commit_closed: bool,
    aborted: bool,
    first_error: Option<String>,
}

struct SharedChannel {
    state: Mutex<SharedState>,
    work_ready: Condvar,
    commit_ready: Condvar,
    space_or_progress: Condvar,
}

impl SharedChannel {
    fn new(max_in_flight: usize) -> Self {
        Self {
            state: Mutex::new(SharedState {
                work_queue: VecDeque::new(),
                commit_queue: VecDeque::new(),
                in_flight: 0,
                max_in_flight: max_in_flight.max(1),
                next_commit_idx: 0,
                committed_height: None,
                work_closed: false,
                commit_closed: false,
                aborted: false,
                first_error: None,
            }),
            work_ready: Condvar::new(),
            commit_ready: Condvar::new(),
            space_or_progress: Condvar::new(),
        }
    }

    fn record_error(&self, err: String) {
        let mut st = self.state.lock();
        if st.first_error.is_none() {
            st.first_error = Some(err);
        }
        st.aborted = true;
        self.work_ready.notify_all();
        self.commit_ready.notify_all();
        self.space_or_progress.notify_all();
    }
}

/// Coordinates dual-lane parallel replay of `ApplicationLogs`, `TokensTracker`,
/// and `StateReads` alongside Lane 0 chain + MPT import.
pub(crate) struct ParallelReplayCoordinator {
    _suspend_guard: NonStateHandlersSuspendGuard,
    shared: Arc<SharedChannel>,
    workers: Vec<JoinHandle<()>>,
    committer: Option<JoinHandle<()>>,
    pending: Option<PendingRange>,
    next_range_idx: u64,
    max_blocks: usize,
    max_txs: usize,
    state_reads_active: bool,
    logs_active: bool,
    min_log_height: u32,
    min_state_reads_height: u32,
    finished: bool,
}

impl ParallelReplayCoordinator {
    /// Starts parallel feature replay if enabled and at least one non-MPT
    /// feature (`ApplicationLogs`, `TokensTracker`, `StateReads`) is active.
    pub(crate) fn try_start(
        system: &Arc<NeoSystem>,
        batching_enabled: bool,
        min_log_height: u32,
        min_state_reads_height: u32,
    ) -> Option<Self> {
        if !batching_enabled || !import_parallel_replay_from_env() {
            return None;
        }

        let logs_service = system
            .get_service::<ApplicationLogsService>()
            .ok()
            .flatten();
        let tracker_service = system.get_service::<TokensTrackerService>().ok().flatten();
        let state_reads_active = system.state_reads().is_enabled();

        if logs_service.is_none() && tracker_service.is_none() && !state_reads_active {
            return None;
        }

        let worker_count = import_replay_workers_from_env();
        let max_blocks = import_replay_max_blocks_from_env();
        let max_txs = import_replay_max_txs_from_env();
        let max_in_flight = worker_count.saturating_add(2);

        let suspend_guard = system.suspend_non_state_service_handlers_and_state_reads();
        let shared = Arc::new(SharedChannel::new(max_in_flight));

        let logs_active = logs_service.is_some();
        let tracker_active = tracker_service.is_some();
        let tracker_settings = tracker_service.as_ref().map(|t| t.settings().clone());

        info!(
            target: "neo",
            worker_count,
            max_in_flight,
            max_blocks,
            max_txs,
            logs_active,
            tracker_active,
            state_reads_active,
            min_log_height,
            min_state_reads_height,
            "starting dual-lane parallel feature replay for .acc import"
        );

        let mut workers = Vec::with_capacity(worker_count);
        for worker_id in 0..worker_count {
            let shared_w = Arc::clone(&shared);
            let sys_w = Arc::clone(system);
            let logs_w = logs_service.clone();
            let tracker_settings_w = tracker_settings.clone();
            let handle = std::thread::Builder::new()
                .name(format!("acc-replay-w{worker_id}"))
                .spawn(move || {
                    worker_loop(
                        shared_w,
                        sys_w,
                        logs_w,
                        tracker_settings_w,
                        state_reads_active,
                        min_log_height,
                        min_state_reads_height,
                    );
                })
                .expect("failed to spawn acc-replay worker thread");
            workers.push(handle);
        }

        let shared_c = Arc::clone(&shared);
        let sys_c = Arc::clone(system);
        let logs_c = logs_service;
        let tracker_c = tracker_service;
        let committer = std::thread::Builder::new()
            .name("acc-replay-commit".to_string())
            .spawn(move || {
                committer_loop(
                    shared_c,
                    sys_c,
                    logs_c,
                    tracker_c,
                    state_reads_active,
                    min_log_height,
                    min_state_reads_height,
                );
            })
            .expect("failed to spawn acc-replay committer thread");

        Some(Self {
            _suspend_guard: suspend_guard,
            shared,
            workers,
            committer: Some(committer),
            pending: None,
            next_range_idx: 0,
            max_blocks,
            max_txs,
            state_reads_active,
            logs_active,
            min_log_height,
            min_state_reads_height,
            finished: false,
        })
    }

    pub(super) fn state_reads_active(&self) -> bool {
        self.state_reads_active
    }

    pub(super) fn logs_active(&self) -> bool {
        self.logs_active
    }

    pub(super) fn min_log_height(&self) -> u32 {
        self.min_log_height
    }

    pub(super) fn min_state_reads_height(&self) -> u32 {
        self.min_state_reads_height
    }

    /// Checks whether any background worker or the ordered committer has failed.
    pub(crate) fn check_error(&self) -> Result<()> {
        let st = self.shared.state.lock();
        if let Some(ref err) = st.first_error {
            bail!("parallel feature replay failed: {err}");
        }
        Ok(())
    }

    /// Must be called immediately BEFORE Lane 0 persists a batch starting at
    /// `first_height`. Pins the store MVCC snapshot at `first_height - 1` when
    /// opening a new range chunk.
    pub(crate) fn ensure_range_started(
        &mut self,
        system: &Arc<NeoSystem>,
        first_height: u32,
    ) -> Result<()> {
        self.check_error()?;
        if self.pending.is_none() {
            let base_snapshot = system.store().snapshot();
            let range_idx = self.next_range_idx;
            self.next_range_idx = self.next_range_idx.saturating_add(1);
            self.pending = Some(PendingRange {
                range_idx,
                start_height: first_height,
                base_snapshot,
                blocks: Vec::new(),
                tx_count: 0,
            });
        }
        Ok(())
    }

    /// Appends Lane 0 committed blocks to the active range chunk and dispatches
    /// it once either the block or transaction threshold is reached.
    pub(crate) fn push_committed_blocks(&mut self, blocks: Vec<Arc<Block>>) -> Result<()> {
        if blocks.is_empty() {
            return Ok(());
        }
        self.check_error()?;
        let Some(pending) = self.pending.as_mut() else {
            bail!("parallel feature replay received committed blocks without an open range");
        };
        let added_txs: usize = blocks.iter().map(|b| b.transactions.len()).sum();
        pending.tx_count = pending.tx_count.saturating_add(added_txs);
        pending.blocks.extend(blocks);
        if pending.blocks.len() >= self.max_blocks || pending.tx_count >= self.max_txs {
            self.dispatch_pending()?;
        }
        Ok(())
    }

    fn dispatch_pending(&mut self) -> Result<()> {
        let Some(pending) = self.pending.take() else {
            return Ok(());
        };
        if pending.blocks.is_empty() {
            return Ok(());
        }
        let last = pending.blocks.last().expect("non-empty pending range");
        let job = ReplayJob {
            range_idx: pending.range_idx,
            start_height: pending.start_height,
            end_height: last.index(),
            end_hash: last.hash(),
            base_snapshot: pending.base_snapshot,
            blocks: pending.blocks,
        };

        let mut st = self.shared.state.lock();
        while !st.aborted && st.in_flight >= st.max_in_flight {
            self.shared.space_or_progress.wait(&mut st);
        }
        if let Some(ref err) = st.first_error {
            bail!("parallel feature replay failed: {err}");
        }
        if st.aborted {
            bail!("parallel feature replay aborted");
        }
        st.in_flight = st.in_flight.saturating_add(1);
        st.work_queue.push_back(job);
        self.shared.work_ready.notify_one();
        Ok(())
    }

    /// Flushes any open range chunk and blocks until the ordered committer has
    /// committed through `target_height` (or returns any worker/committer error).
    pub(super) fn flush_and_wait_until(&mut self, target_height: u32) -> Result<()> {
        self.dispatch_pending()?;
        let mut st = self.shared.state.lock();
        while !st.aborted
            && (st.in_flight > 0 || st.committed_height.is_none_or(|h| h < target_height))
        {
            if st.in_flight == 0 && st.committed_height.is_none() {
                // No blocks were ever dispatched (e.g. 0 imported blocks).
                break;
            }
            self.shared.space_or_progress.wait(&mut st);
        }
        if let Some(ref err) = st.first_error {
            bail!("parallel feature replay failed: {err}");
        }
        if st.aborted {
            bail!("parallel feature replay aborted");
        }
        Ok(())
    }

    /// Flushes all remaining ranges, waits for completion, joins all threads,
    /// and restores suspended handlers on the [`NeoSystem`].
    pub(crate) fn finish(mut self, final_height: u32) -> Result<()> {
        let wait_res = self.flush_and_wait_until(final_height);
        self.shutdown_threads(wait_res.is_err());
        self.finished = true;
        wait_res?;
        self.check_error()
    }

    /// Aborts background work and joins all threads cleanly without blocking
    /// on remaining queued jobs.
    pub(crate) fn abort(mut self) {
        self.pending = None;
        self.shutdown_threads(true);
        self.finished = true;
    }

    fn shutdown_threads(&mut self, abort: bool) {
        {
            let mut st = self.shared.state.lock();
            if abort {
                st.aborted = true;
                st.work_queue.clear();
            }
            st.work_closed = true;
            self.shared.work_ready.notify_all();
            self.shared.space_or_progress.notify_all();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
        {
            let mut st = self.shared.state.lock();
            if abort {
                st.commit_queue.clear();
            }
            st.commit_closed = true;
            self.shared.commit_ready.notify_all();
            self.shared.space_or_progress.notify_all();
        }
        if let Some(handle) = self.committer.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ParallelReplayCoordinator {
    fn drop(&mut self) {
        if !self.finished {
            self.pending = None;
            self.shutdown_threads(true);
            self.finished = true;
        }
    }
}

fn worker_loop(
    shared: Arc<SharedChannel>,
    system: Arc<NeoSystem>,
    logs_service: Option<Arc<ApplicationLogsService>>,
    tracker_settings: Option<neo_rpc_server::tokens_tracker::TokensTrackerSettings>,
    state_reads_active: bool,
    min_log_height: u32,
    min_state_reads_height: u32,
) {
    loop {
        let job = {
            let mut st = shared.state.lock();
            loop {
                if st.aborted {
                    return;
                }
                if let Some(job) = st.work_queue.pop_front() {
                    break Some(job);
                }
                if st.work_closed {
                    break None;
                }
                shared.work_ready.wait(&mut st);
            }
        };

        let Some(job) = job else {
            return;
        };

        match execute_replay_job(
            &system,
            logs_service.as_deref(),
            tracker_settings.as_ref(),
            state_reads_active,
            min_log_height,
            min_state_reads_height,
            job,
        ) {
            Ok(result) => {
                let mut st = shared.state.lock();
                if st.aborted {
                    return;
                }
                st.commit_queue.push_back(result);
                shared.commit_ready.notify_one();
            }
            Err(err) => {
                shared.record_error(err);
                return;
            }
        }
    }
}

/// Recover missing genesis indexes on an existing height-zero ledger. Execute
/// the canonical block on an empty overlay, never against the post-genesis
/// ledger. Just like a normal replay, build all deltas before publishing.
pub(crate) fn replay_genesis_indexes(
    system: &Arc<NeoSystem>,
    logs: Option<&ApplicationLogsService>,
    tracker: Option<&TokensTrackerService>,
) -> Result<()> {
    let block = system.genesis_block();
    let hash = block.hash();
    let result = execute_replay_job(
        system,
        logs,
        tracker.map(TokensTrackerService::settings),
        false,
        0,
        0,
        ReplayJob {
            range_idx: 0,
            start_height: 0,
            end_height: 0,
            end_hash: hash,
            base_snapshot: neo_storage::persistence::providers::MemoryStore::new()
                .try_snapshot()?,
            blocks: vec![block],
        },
    )
    .map_err(anyhow::Error::msg)?;
    if let Some(logs) = logs {
        logs.commit_external_batch(result.log_records, (0, hash))
            .map_err(anyhow::Error::msg)?;
    }
    if let Some(tracker) = tracker {
        tracker
            .commit_external_range(result.tracker_deltas, Some(0), 0, Some(hash))
            .map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

fn execute_replay_job(
    system: &Arc<NeoSystem>,
    logs_service: Option<&ApplicationLogsService>,
    tracker_settings: Option<&neo_rpc_server::tokens_tracker::TokensTrackerSettings>,
    state_reads_active: bool,
    min_log_height: u32,
    min_state_reads_height: u32,
    job: ReplayJob,
) -> Result<ReplayResult, String> {
    let ReplayJob {
        range_idx,
        start_height,
        end_height,
        end_hash,
        base_snapshot,
        blocks,
    } = job;

    let need_logs = logs_service.is_some() && end_height >= min_log_height;
    let need_state_reads = state_reads_active && end_height >= min_state_reads_height;
    let need_tracker = tracker_settings.is_some();

    if !need_logs && !need_state_reads && !need_tracker {
        drop(base_snapshot);
        return Ok(ReplayResult {
            range_idx,
            start_height,
            end_height,
            end_hash,
            log_records: Vec::new(),
            tracker_deltas: BTreeMap::new(),
            state_reads_non_empty: Vec::new(),
        });
    }

    let capture_receipts = need_logs || need_tracker;
    let mut log_records: Vec<(Vec<u8>, Vec<u8>)> = if need_logs {
        Vec::with_capacity(blocks.len())
    } else {
        Vec::new()
    };
    let mut state_reads_non_empty: Vec<(u32, Vec<(Vec<u8>, Vec<u8>)>)> = Vec::new();

    let tracker_delta = tracker_settings.map(|_| Arc::new(DeltaRecordingStore::new()));
    let worker_tracker = match (tracker_settings, tracker_delta.as_ref()) {
        (Some(settings), Some(delta)) => {
            let tracker = TokensTracker::new(
                settings.clone(),
                Arc::clone(delta) as Arc<dyn Store>,
                Arc::clone(system),
            );
            tracker.begin_batch_session();
            Some(tracker)
        }
        _ => None,
    };

    // Execute the full range on an isolated RangeOverlayStore.
    // `base_snapshot` is moved in and dropped immediately when this returns.
    system.replay_block_range_on_snapshot(
        base_snapshot,
        &blocks,
        need_state_reads,
        capture_receipts,
        |block, post_snapshot, executed, reads| {
            let height = block.index();
            if need_logs
                && height >= min_log_height
                && let Some(logs) = logs_service
            {
                let encoded = logs.encode_block_logs(block, executed)?;
                log_records.extend(encoded);
            }
            if let Some(tracker) = worker_tracker.as_ref() {
                tracker.index_block_direct(block, post_snapshot, executed)?;
            }
            if need_state_reads
                && height >= min_state_reads_height
                && let Some(pairs) = reads
                && !pairs.is_empty()
            {
                state_reads_non_empty.push((height, pairs));
            }
            Ok(())
        },
    )?;

    let tracker_deltas = if let Some(tracker) = worker_tracker {
        tracker.end_batch_session()?;
        tracker_delta
            .expect("delta store present with worker tracker")
            .take_deltas()
    } else {
        BTreeMap::new()
    };

    Ok(ReplayResult {
        range_idx,
        start_height,
        end_height,
        end_hash,
        log_records,
        tracker_deltas,
        state_reads_non_empty,
    })
}

fn committer_loop(
    shared: Arc<SharedChannel>,
    system: Arc<NeoSystem>,
    logs_service: Option<Arc<ApplicationLogsService>>,
    tracker_service: Option<Arc<TokensTrackerService>>,
    state_reads_active: bool,
    min_log_height: u32,
    min_state_reads_height: u32,
) {
    let mut reorder_buf: BTreeMap<u64, ReplayResult> = BTreeMap::new();
    let mut next_idx = 0u64;

    loop {
        let incoming = {
            let mut st = shared.state.lock();
            loop {
                if st.aborted {
                    return;
                }
                if !st.commit_queue.is_empty() {
                    break std::mem::take(&mut st.commit_queue);
                }
                if st.commit_closed {
                    return;
                }
                shared.commit_ready.wait(&mut st);
            }
        };

        for res in incoming {
            reorder_buf.insert(res.range_idx, res);
        }

        while let Some(res) = reorder_buf.remove(&next_idx) {
            if let Some(logs) = logs_service.as_ref()
                && res.end_height >= min_log_height
                && let Err(err) =
                    logs.commit_external_batch(res.log_records, (res.end_height, res.end_hash))
            {
                shared.record_error(format!(
                    "application logs commit failed for range {}..={}: {err}",
                    res.start_height, res.end_height
                ));
                return;
            }
            if let Some(tracker) = tracker_service.as_ref()
                && let Err(err) = tracker.commit_external_range(
                    res.tracker_deltas,
                    Some(res.start_height),
                    res.end_height,
                    Some(res.end_hash),
                )
            {
                shared.record_error(format!(
                    "tokens tracker commit failed for range {}..={}: {err}",
                    res.start_height, res.end_height
                ));
                return;
            }
            if state_reads_active
                && res.end_height >= min_state_reads_height
                && let Err(err) = system.state_reads().commit_range_batch(
                    res.start_height.max(min_state_reads_height),
                    res.end_height,
                    res.state_reads_non_empty,
                )
            {
                shared.record_error(format!(
                    "state reads commit failed for range {}..={}: {err}",
                    res.start_height, res.end_height
                ));
                return;
            }

            next_idx = next_idx.saturating_add(1);
            let mut st = shared.state.lock();
            st.in_flight = st.in_flight.saturating_sub(1);
            st.next_commit_idx = next_idx;
            st.committed_height = Some(res.end_height);
            shared.space_or_progress.notify_all();
        }
    }
}
