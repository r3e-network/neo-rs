//! Speculative parallel transaction execution with ordered commit (Task 45 / Phase 7B).
//!
//! Task 44 made every application engine able to report the exact storage reads, range
//! reads and writes it performed (`neo_vm::RwSetTracker`), for free when unused. This
//! module turns that into a scheduler.
//!
//! # Shape
//!
//! The canonical pipeline executes transactions strictly serially over one shared child
//! overlay (`neo_ledger::persistence::execute_serially`). [`ParallelTransactionLoop`]
//! keeps that implementation available and adds a second one:
//!
//! 1. **Speculative phase** — every transaction runs on its own thread against its own
//!    overlay of the *pre-block* snapshot (`PersistenceDataCache::clone_cache`), with read-write set
//!    recording enabled. Nothing is committed and nothing is published.
//! 2. **Ordered validation phase** — the captured runs are walked in block order. A run
//!    is committed when its read set does not intersect the writes already committed by
//!    earlier transactions in this block; otherwise the transaction is re-executed
//!    serially against the current committed state, exactly like the serial loop would.
//!
//! # Why this is deterministic
//!
//! * Overlays are per-transaction and are folded into the base snapshot in block order,
//!   so the final merged state is the serial result regardless of the thread schedule.
//! * Every speculative run starts from generation zero on the same pre-block snapshot,
//!   so validation compares *structure* (did anyone write a key this run read?) rather
//!   than versions. Versions cannot answer that question here: a run that reads its own
//!   write observes the same version a predecessor's write would have.
//! * Detailed observations are published only during ordered validation, so the
//!   `ApplicationExecuted` sequence, the receipts and the fault observations all follow
//!   block order even though execution did not.
//! * A faulted speculative run never merges its overlay and never contributes its writes
//!   to the committed set, matching the serial `reset()` disposal.
//! * Any unexpected error during speculation discards every speculative result and
//!   replays the whole block through the serial loop. Nothing has been merged at that
//!   point, so the fallback is the canonical path, not an approximation.
//!
//! # Isolation of the native cache
//!
//! Each speculative run receives a private `NativeContractsCache`. The shared cache is
//! mutable and would let one transaction observe another transaction's contract
//! deployment. A private cache misses into the snapshot instead, where the read is
//! recorded, so any difference caused by a concurrent transaction becomes a detected
//! conflict rather than a silently stale hit.

use std::sync::Arc;
use std::time::Instant;

use neo_ledger::persistence::{
    ApplicationEnginePort, BlockTransactionView, EngineFactory, FaultCategory, FaultObservation,
    LedgerError, LedgerResult, MAX_PENDING_FAULT_OBSERVATIONS_PER_BLOCK, NativeCacheHandle,
    PersistenceStage, SpeculativeExecution, TransactionLoopContext, TransactionLoopOutcome,
    TransactionLoopStrategy, execute_serially, persist_huyao_transaction_vm_state,
};
use neo_native_contracts::LedgerContract;
use neo_primitives::{UInt256, Verifiable};
use neo_protocol::payloads::Transaction;
use neo_smart_contract::application_engine::{
    LedgerTransactionStates, NativeContractsCache, invalidate_global_contract_metadata_cache,
};
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::{RwKey, RwSetTracker, VmState};
use parking_lot::Mutex;
use rayon::prelude::*;

mod prewarm;
#[cfg(test)]
mod tests;

use super::persistence::ExecutionStats;

/// Generation every speculative run is stamped with.
///
/// All runs observe the same pre-block snapshot, so they share one generation and
/// validation relies on structural conflict detection rather than versions.
const SPECULATION_GENERATION: u64 = 0;

/// Maximum parallel speculation rounds executed per block.
const MAX_SPECULATION_WAVES: usize = 3;

/// Minimum invalidated remaining transactions required to launch a parallel re-speculation wave.
const RESPECULATE_MIN_INVALIDATED: usize = 4;

/// Maximum transactions speculated in a single parallel batch window.
const MAX_SPECULATION_WINDOW: usize = 512;

/// One transaction executed ahead of commit order.
struct SpeculatedTransaction {
    /// Isolated overlay the run wrote into; merged only if the run is accepted.
    overlay: Arc<PersistenceDataCache>,
    /// The engine port, retained only when a port holds an un-extracted pending capture.
    port: Option<Box<dyn ApplicationEnginePort>>,
    /// Extracted capture publisher so the engine port can return to the worker pool immediately.
    pending_publish: Option<Box<dyn FnOnce() + Send>>,
    /// Receipt and read-write set captured by the run.
    execution: SpeculativeExecution,
    /// Speculation wave index against which this run was executed.
    spec_wave: usize,
}

/// Speculative parallel scheduler for step 10 of the persistence pipeline.
///
/// Construct one per block, hand it to
/// [`neo_ledger::persistence::persist_block_with_loop_strategy`], and drop it. The
/// counters it feeds live in [`ExecutionStats`] and only ever observe decisions the
/// scheduler already made.
#[derive(Debug)]
pub struct ParallelTransactionLoop {
    stats: Arc<ExecutionStats>,
    min_transactions: usize,
}

impl ParallelTransactionLoop {
    /// Minimum block size worth speculating.
    ///
    /// A single transaction cannot overlap with anything, so it takes the serial path
    /// and avoids the overlay and thread-pool overhead entirely.
    pub const MIN_PARALLEL_TRANSACTIONS: usize = 2;

    /// Creates a scheduler reporting to `stats`.
    pub fn new(stats: Arc<ExecutionStats>) -> Self {
        Self {
            stats,
            min_transactions: Self::MIN_PARALLEL_TRANSACTIONS,
        }
    }

    /// Overrides the minimum block size that triggers speculation.
    ///
    /// The value is clamped to at least [`Self::MIN_PARALLEL_TRANSACTIONS`]: running a
    /// single transaction "in parallel" is strictly slower and cannot change a result.
    pub fn with_min_transactions(mut self, min_transactions: usize) -> Self {
        self.min_transactions = min_transactions.max(Self::MIN_PARALLEL_TRANSACTIONS);
        self
    }

    /// Runs the canonical serial loop while counting it as a serial block.
    fn run_serially(
        &self,
        engines: &dyn EngineFactory,
        context: &TransactionLoopContext<'_>,
        transaction_states: LedgerTransactionStates,
    ) -> LedgerResult<TransactionLoopOutcome> {
        let started = Instant::now();
        let outcome = execute_serially(engines, context, transaction_states);
        self.stats.record_serial_elapsed(started.elapsed());
        self.stats.record_serial_fallback();
        outcome
    }
}

impl TransactionLoopStrategy for ParallelTransactionLoop {
    fn execute(
        &self,
        engines: &dyn EngineFactory,
        context: &TransactionLoopContext<'_>,
        transaction_states: LedgerTransactionStates,
    ) -> LedgerResult<TransactionLoopOutcome> {
        let transactions = &context.block.transactions;
        if transactions.len() < self.min_transactions {
            return self.run_serially(engines, context, transaction_states);
        }

        let started = Instant::now();
        prewarm::prewarm_block_snapshot(context);
        let tx_count = transactions.len();
        let mut states = transaction_states;
        let mut outcome = TransactionLoopOutcome::default();
        let mut dropped_faults = 0u64;
        let mut replay_overlay: Option<Arc<PersistenceDataCache>> = None;
        let mut replay_port: Option<Box<dyn ApplicationEnginePort>> = None;
        let mut recorded_speculative_block = false;
        let mut serial_fallback_from: Option<usize> = None;

        const CONTRACT_MANAGEMENT_ID: i32 = -1;
        const POLICY_CONTRACT_ID: i32 = -7;
        for window_start in (0..tx_count).step_by(MAX_SPECULATION_WINDOW) {
            let window_end = (window_start + MAX_SPECULATION_WINDOW).min(tx_count);
            if window_end - window_start < self.min_transactions {
                serial_fallback_from = Some(window_start);
                break;
            }
            let policy_clean = !context
                .base_snapshot
                .has_pending_contract_writes(POLICY_CONTRACT_ID);
            let contract_mgmt_clean = !context
                .base_snapshot
                .has_pending_contract_writes(CONTRACT_MANAGEMENT_ID);
            let base_native_entries = context
                .native_cache
                .lock()
                .fork_for_speculation_with_metadata(policy_clean, contract_mgmt_clean);
            let window_slice = &transactions[window_start..window_end];
            // Target ~16 txs per Rayon worker so small blocks (e.g. 32 txs) launch 2
            // workers instead of 5+, avoiding Windows Rayon wakeup and engine-open
            // overhead while keeping 128-512 tx blocks fully scaled across cores.
            let worker_count = (window_slice.len() / 16)
                .clamp(2, rayon::current_num_threads().max(2))
                .min(window_slice.len());
            let chunk_size = window_slice.len().div_ceil(worker_count);
            let chunk_results: Vec<(
                Vec<Option<SpeculatedTransaction>>,
                Option<NativeCacheHandle>,
            )> = window_slice
                .par_chunks(chunk_size)
                .enumerate()
                .map(|(chunk_idx, chunk)| {
                    let base_offset = window_start + chunk_idx * chunk_size;
                    let mut worker_port: Option<Box<dyn ApplicationEnginePort>> = None;
                    let mut worker_native_cache: Option<NativeCacheHandle> = None;
                    let mut out = Vec::with_capacity(chunk.len());
                    for (offset, transaction) in chunk.iter().enumerate() {
                        out.push(speculate(
                            engines,
                            context,
                            base_offset + offset,
                            transaction,
                            0,
                            &base_native_entries,
                            policy_clean,
                            contract_mgmt_clean,
                            &mut worker_port,
                            &mut worker_native_cache,
                        ));
                    }
                    (out, worker_native_cache)
                })
                .collect();
            let mut speculations: Vec<Option<SpeculatedTransaction>> =
                Vec::with_capacity(window_slice.len());
            let mut worker_caches: Vec<NativeCacheHandle> = Vec::with_capacity(chunk_results.len());
            for (chunk, cache_opt) in chunk_results {
                speculations.extend(chunk);
                if let Some(cache) = cache_opt {
                    worker_caches.push(cache);
                }
            }

            // A partially speculative window is not partially committed; if it
            // happens on the very first window, fall back cleanly to the canonical
            // serial loop. Later windows replay serially from `window_start`.
            if speculations.iter().any(Option::is_none) {
                if window_start == 0 {
                    self.stats.record_parallel_elapsed(started.elapsed());
                    return self.run_serially(engines, context, states);
                }
                serial_fallback_from = Some(window_start);
                break;
            }

            if !recorded_speculative_block {
                self.stats.record_speculative_block();
                recorded_speculative_block = true;
            }
            self.stats.record_speculative_transactions(
                u64::try_from(window_end - window_start).unwrap_or(u64::MAX),
            );

            self.validate_window(
                engines,
                context,
                window_start,
                speculations,
                &mut states,
                &mut outcome,
                &mut dropped_faults,
                &mut replay_overlay,
                &mut replay_port,
            )?;

            // Propagate read-only metadata learned by wave-clean workers back into the
            // shared block cache so subsequent blocks/windows hit warm presence,
            // blocked-account, and fee-whitelist entries without re-reading storage.
            let post_policy_clean = policy_clean
                && !context
                    .base_snapshot
                    .has_pending_contract_writes(POLICY_CONTRACT_ID);
            let post_cm_clean = contract_mgmt_clean
                && !context
                    .base_snapshot
                    .has_pending_contract_writes(CONTRACT_MANAGEMENT_ID);
            if !worker_caches.is_empty() && (post_policy_clean || post_cm_clean) {
                let mut shared = context.native_cache.lock();
                for worker_cache in &worker_caches {
                    let guard = worker_cache.lock();
                    shared.merge_learned_metadata(&guard, post_policy_clean, post_cm_clean);
                }
            }
        }

        if let Some(fallback_start) = serial_fallback_from {
            let block = context.block;
            let block_hash = block.hash();
            let block_height = block.index();
            let fault_limit = context
                .fault_capacity
                .min(MAX_PENDING_FAULT_OBSERVATIONS_PER_BLOCK);
            let overlay = replay_overlay
                .get_or_insert_with(|| Arc::new(context.base_snapshot.clone_cache_from_arc()));
            let mut committed = RwSetTracker::new_conflict_only(0);
            for index in fallback_start..tx_count {
                replay_serially(
                    engines,
                    context,
                    overlay,
                    &mut replay_port,
                    index,
                    &block.transactions[index],
                    &context.transaction_hashes[index],
                    &mut states,
                    &mut committed,
                    &mut outcome,
                    fault_limit,
                    &mut dropped_faults,
                    block_hash,
                    block_height,
                )?;
            }
        }

        outcome.transaction_states = states;
        outcome.dropped_faults = dropped_faults;
        self.stats.record_parallel_elapsed(started.elapsed());
        Ok(outcome)
    }

    fn on_empty_block_skipped(&self) {
        self.stats.record_serial_fallback();
    }
}

impl ParallelTransactionLoop {
    /// Commits one speculative window in block order, replaying whatever conflicts
    /// and launching bounded Block-STM parallel re-speculation waves when a committed
    /// conflict invalidates multiple downstream transactions.
    #[allow(clippy::too_many_arguments)]
    fn validate_window(
        &self,
        engines: &dyn EngineFactory,
        context: &TransactionLoopContext<'_>,
        window_start: usize,
        mut speculations: Vec<Option<SpeculatedTransaction>>,
        states: &mut LedgerTransactionStates,
        outcome: &mut TransactionLoopOutcome,
        dropped_faults: &mut u64,
        replay_overlay: &mut Option<Arc<PersistenceDataCache>>,
        replay_port: &mut Option<Box<dyn ApplicationEnginePort>>,
    ) -> LedgerResult<()> {
        let block = context.block;
        let block_hash = block.hash();
        let block_height = block.index();
        let fault_limit = context
            .fault_capacity
            .min(MAX_PENDING_FAULT_OBSERVATIONS_PER_BLOCK);

        let mut committed_waves: Vec<RwSetTracker> = vec![RwSetTracker::new_conflict_only(0)];
        let mut current_wave = 0usize;
        let mut wave_conflicts = 0usize;
        let mut window_conflicts = 0usize;
        let mut respeculation_disabled = false;
        let window_len = speculations.len();
        let mut pending_merges: Vec<Arc<PersistenceDataCache>> = Vec::with_capacity(window_len);
        let mut pending_huyao_states: Vec<(UInt256, VmState)> = Vec::new();

        for local_index in 0..window_len {
            let index = window_start + local_index;
            let tx_hash = context.transaction_hashes[index];
            let transaction = &block.transactions[index];
            let speculation = speculations[local_index].take();

            let accepted = speculation.filter(|candidate| {
                !committed_waves[candidate.spec_wave..]
                    .iter()
                    .any(|wave| wave.conflicts_with(&candidate.execution.rw_set))
            });

            let Some(candidate) = accepted else {
                flush_pending_window_writes(
                    context.base_snapshot,
                    &mut pending_merges,
                    &mut pending_huyao_states,
                )?;
                self.stats.record_speculative_conflict();
                self.stats.record_speculative_reexecution();
                wave_conflicts += 1;
                window_conflicts += 1;
                let overlay = replay_overlay
                    .get_or_insert_with(|| Arc::new(context.base_snapshot.clone_cache_from_arc()));
                replay_serially(
                    engines,
                    context,
                    overlay,
                    replay_port,
                    index,
                    transaction,
                    &tx_hash,
                    states,
                    &mut committed_waves[current_wave],
                    outcome,
                    fault_limit,
                    dropped_faults,
                    block_hash,
                    block_height,
                )?;

                if !respeculation_disabled
                    && window_conflicts >= RESPECULATE_MIN_INVALIDATED * 2
                    && window_conflicts * 2 > local_index + 1
                {
                    respeculation_disabled = true;
                    for slot in &mut speculations[(local_index + 1)..] {
                        *slot = None;
                    }
                } else if !respeculation_disabled
                    && current_wave + 1 < MAX_SPECULATION_WAVES
                    && (wave_conflicts == 1
                        || wave_conflicts.is_multiple_of(RESPECULATE_MIN_INVALIDATED))
                {
                    let invalidated: Vec<usize> = ((local_index + 1)..window_len)
                        .filter(|&j| {
                            speculations[j].as_ref().is_some_and(|candidate| {
                                committed_waves[candidate.spec_wave..]
                                    .iter()
                                    .any(|wave| wave.conflicts_with(&candidate.execution.rw_set))
                            })
                        })
                        .collect();
                    if invalidated.len() >= RESPECULATE_MIN_INVALIDATED {
                        for &j in &invalidated {
                            speculations[j] = None;
                        }
                        current_wave += 1;
                        wave_conflicts = 0;
                        committed_waves.push(RwSetTracker::new_conflict_only(0));
                        const CONTRACT_MANAGEMENT_ID: i32 = -1;
                        const POLICY_CONTRACT_ID: i32 = -7;
                        let policy_clean = !context
                            .base_snapshot
                            .has_pending_contract_writes(POLICY_CONTRACT_ID);
                        let contract_mgmt_clean = !context
                            .base_snapshot
                            .has_pending_contract_writes(CONTRACT_MANAGEMENT_ID);
                        let base_native_entries = context
                            .native_cache
                            .lock()
                            .fork_for_speculation_with_metadata(policy_clean, contract_mgmt_clean);
                        let chunk_size = invalidated.len().div_ceil(
                            (invalidated.len() / 16)
                                .clamp(2, rayon::current_num_threads().max(2))
                                .min(invalidated.len()),
                        );
                        let re_speculated_chunks: Vec<Vec<(usize, Option<SpeculatedTransaction>)>> =
                            invalidated
                                .par_chunks(chunk_size)
                                .map(|chunk| {
                                    let mut worker_port: Option<Box<dyn ApplicationEnginePort>> =
                                        None;
                                    let mut worker_native_cache: Option<NativeCacheHandle> = None;
                                    let mut out = Vec::with_capacity(chunk.len());
                                    for &j in chunk {
                                        out.push((
                                            j,
                                            speculate(
                                                engines,
                                                context,
                                                window_start + j,
                                                &block.transactions[window_start + j],
                                                current_wave,
                                                &base_native_entries,
                                                policy_clean,
                                                contract_mgmt_clean,
                                                &mut worker_port,
                                                &mut worker_native_cache,
                                            ),
                                        ));
                                    }
                                    out
                                })
                                .collect();
                        for chunk in re_speculated_chunks {
                            for (j, spec) in chunk {
                                speculations[j] = spec;
                            }
                        }
                    }
                }
                continue;
            };

            let SpeculatedTransaction {
                overlay,
                port,
                pending_publish,
                execution,
                spec_wave: _,
            } = candidate;
            let huyao_enabled = execution.huyao_enabled;
            let unknown_hardfork_fault = execution.unknown_hardfork_fault;
            let receipt = execution.receipt;
            let receipt_vm_state = receipt.vm_state;
            let receipt_exception = receipt.exception.is_some();
            let receipt_gas = receipt.gas_consumed;

            match receipt_vm_state {
                // Step 10a — HALT: release the observation, then merge the overlay. The
                // publication order matches the serial loop, which captures the receipt
                // before it merges.
                VmState::HALT => {
                    if let Some(publish) = pending_publish {
                        publish();
                    } else if let Some(mut port) = port {
                        port.publish_capture();
                    }
                    // The state token is cumulative across the block, so the mark has to
                    // be applied here, in block order, instead of carrying the engine's
                    // own copy forward.
                    if huyao_enabled {
                        states.mark_vm_state_persisted(&tx_hash, receipt_vm_state);
                    } else {
                        states.mark_vm_state(&tx_hash, receipt_vm_state);
                    }
                    if context.detailed {
                        outcome.receipts.push(receipt);
                    }
                    if huyao_enabled {
                        pending_huyao_states.push((tx_hash, receipt_vm_state));
                        record_huyao_tx_rw_write(&mut committed_waves[current_wave], &tx_hash);
                    }
                    pending_merges.push(overlay);
                    invalidate_native_caches_if_needed(&execution.rw_set, context.native_cache);
                    committed_waves[current_wave].merge_committed_owned(execution.rw_set);
                }
                // Step 10b — FAULT: the overlay is dropped instead of merged, matching
                // the serial `reset()`. The run's writes never materialise, so they must
                // not enter the committed set either.
                VmState::FAULT => {
                    if let Some(hardfork_name) = unknown_hardfork_fault {
                        return Err(LedgerError::UnknownHardforkFault {
                            transaction_hash: tx_hash,
                            hardfork_name,
                        });
                    }
                    if let Some(publish) = pending_publish {
                        publish();
                    } else if let Some(mut port) = port {
                        port.publish_capture();
                    }
                    if huyao_enabled {
                        states.mark_vm_state_persisted(&tx_hash, receipt_vm_state);
                    } else {
                        states.mark_vm_state(&tx_hash, receipt_vm_state);
                    }
                    if context.detailed {
                        outcome.receipts.push(receipt);
                    }
                    if huyao_enabled {
                        pending_huyao_states.push((tx_hash, receipt_vm_state));
                        record_huyao_tx_rw_write(&mut committed_waves[current_wave], &tx_hash);
                    }
                    drop(overlay);
                    stage_fault(
                        &mut outcome.faults,
                        dropped_faults,
                        fault_limit,
                        FaultObservation {
                            transaction_hash: tx_hash,
                            block_height,
                            block_hash,
                            vm_state: VmState::FAULT,
                            category: fault_category(receipt_exception),
                            gas_consumed: receipt_gas,
                        },
                    );
                }
                // Step 10c — any other VM state aborts before any commit side effect.
                other => {
                    return Err(LedgerError::UnexpectedVmState {
                        transaction_hash: tx_hash,
                        vm_state: other,
                    });
                }
            }
        }

        flush_pending_window_writes(
            context.base_snapshot,
            &mut pending_merges,
            &mut pending_huyao_states,
        )?;

        Ok(())
    }
}

/// Executes one transaction against its own overlay of the pre-block snapshot.
///
/// Returns `None` when the run cannot produce a usable speculative result. Any such
/// block falls back to the serial loop; the caller never sees a partial speculation.
#[allow(clippy::too_many_arguments)]
fn speculate(
    engines: &dyn EngineFactory,
    context: &TransactionLoopContext<'_>,
    tx_index: usize,
    transaction: &Transaction,
    spec_wave: usize,
    base_native_entries: &NativeContractsCache,
    policy_clean: bool,
    contract_mgmt_clean: bool,
    worker_port: &mut Option<Box<dyn ApplicationEnginePort>>,
    worker_native_cache: &mut Option<NativeCacheHandle>,
) -> Option<SpeculatedTransaction> {
    let overlay = Arc::new(context.base_snapshot.clone_cache_from_arc());
    let container: Arc<dyn Verifiable> = Arc::new(BlockTransactionView::new(
        Arc::clone(context.block),
        tx_index,
    ));

    let reused = worker_port.take().and_then(|mut existing| {
        existing
            .try_reset_for_next_speculation(
                Arc::clone(&container),
                Arc::clone(&overlay),
                transaction.system_fee(),
                context.seeded,
            )
            .then_some(existing)
    });
    let mut port = match reused {
        Some(existing) => existing,
        None => {
            // Private cache: see the module-level "Isolation of the native cache" note,
            // seeded with immutable compiled native ABI descriptors plus wave-clean
            // policy/presence caches (every speculative hit records its exact storage
            // key in `RwSetTracker`).
            let native_cache: NativeCacheHandle =
                Arc::clone(worker_native_cache.get_or_insert_with(|| {
                    Arc::new(Mutex::new(
                        base_native_entries
                            .fork_for_speculation_with_metadata(policy_clean, contract_mgmt_clean),
                    ))
                }));
            engines
                .open_application(
                    container,
                    Arc::clone(&overlay),
                    Arc::clone(context.block),
                    transaction.system_fee(),
                    context.seeded,
                    &native_cache,
                )
                .ok()?
        }
    };
    port.enable_rw_set_tracking_conflict_only(SPECULATION_GENERATION);
    port.record_policy_init_reads();
    let script = transaction.script();
    port.load_script_ref(script).ok()?;

    let started = context.profiler.map(|_| Instant::now());
    port.execute_allow_fault_with_script(script);
    if let (Some(profiler), Some(started)) = (context.profiler, started) {
        profiler.record(PersistenceStage::TransactionVm, started.elapsed());
    }
    port.verify_execution().ok()?;

    let execution = port.capture_speculative(context.detailed)?;
    let pending_publish = port.take_pending_capture_publisher();
    let port = if pending_publish.is_none() && port.has_pending_capture() {
        Some(port)
    } else {
        // Retain the engine in this Rayon worker's local slot so subsequent
        // transactions in the same wave reuse it with zero pool lock contention.
        *worker_port = Some(port);
        None
    };
    Some(SpeculatedTransaction {
        overlay,
        port,
        pending_publish,
        execution,
        spec_wave,
    })
}

/// Re-executes one conflicting transaction against the current committed state.
///
/// This is the serial loop body for a single transaction, including the read-write set
/// capture: a replayed transaction's writes have to enter the committed set, otherwise a
/// later transaction that speculatively read one of those keys would not be detected as
/// stale.
#[allow(clippy::too_many_arguments)]
fn replay_serially(
    engines: &dyn EngineFactory,
    context: &TransactionLoopContext<'_>,
    overlay: &Arc<PersistenceDataCache>,
    replay_port: &mut Option<Box<dyn ApplicationEnginePort>>,
    tx_index: usize,
    transaction: &Transaction,
    tx_hash: &UInt256,
    states: &mut LedgerTransactionStates,
    committed: &mut RwSetTracker,
    outcome: &mut TransactionLoopOutcome,
    fault_limit: usize,
    dropped_faults: &mut u64,
    block_hash: UInt256,
    block_height: u32,
) -> LedgerResult<()> {
    let container: Arc<dyn Verifiable> = Arc::new(BlockTransactionView::new(
        Arc::clone(context.block),
        tx_index,
    ));
    let reused = replay_port.take().and_then(|mut existing| {
        existing
            .try_reset_for_next_transaction(
                Arc::clone(&container),
                transaction.system_fee(),
                context.seeded,
            )
            .then_some(existing)
    });
    let mut port = match reused {
        Some(existing) => existing,
        None => engines.open_application(
            container,
            Arc::clone(overlay),
            Arc::clone(context.block),
            transaction.system_fee(),
            context.seeded,
            context.native_cache,
        )?,
    };
    port.set_transaction_states(std::mem::take(states));
    port.enable_rw_set_tracking_conflict_only(SPECULATION_GENERATION);
    port.record_policy_init_reads();
    let script = transaction.script();
    port.load_script_ref(script)?;

    let started = context.profiler.map(|_| Instant::now());
    let vm_state = port.execute_allow_fault_with_script(script);
    if let (Some(profiler), Some(started)) = (context.profiler, started) {
        profiler.record(PersistenceStage::TransactionVm, started.elapsed());
    }
    port.verify_execution()?;

    if !context.detailed {
        // `capture_speculative(false)` projects the receipt without touching the state
        // token, so the replay records the VM state exactly like the serial loop does.
        port.record_transaction_vm_state(tx_hash, vm_state);
    }
    let execution =
        port.capture_speculative(context.detailed)
            .ok_or_else(|| LedgerError::Engine {
                message: "replayed transaction produced no read-write set".to_string(),
            })?;
    let huyao_enabled = port.is_huyao_enabled();
    let receipt = execution.receipt;
    let receipt_exception = receipt.exception.is_some();
    let receipt_gas = receipt.gas_consumed;
    *states = port.take_transaction_states();
    if context.detailed {
        outcome.receipts.push(receipt);
    }

    match vm_state {
        VmState::HALT => {
            port.publish_capture();
            record_huyao_transaction_vm_state(
                huyao_enabled,
                context.base_snapshot,
                committed,
                tx_hash,
                vm_state,
            )?;
            if huyao_enabled {
                states.mark_vm_state_persisted(tx_hash, vm_state);
            }
            context.base_snapshot.merge_from_child(overlay);
            invalidate_native_caches_if_needed(&execution.rw_set, context.native_cache);
            committed.merge_committed_owned(execution.rw_set);
        }
        VmState::FAULT => {
            // Same C# v3.11.2 `Blockchain.Persist` rethrow semantics as the
            // serial loop: an unknown hardfork halts the node.
            if let Some(hardfork_name) = port.fault_unknown_hardfork_name() {
                return Err(LedgerError::UnknownHardforkFault {
                    transaction_hash: *tx_hash,
                    hardfork_name,
                });
            }
            port.publish_capture();
            record_huyao_transaction_vm_state(
                huyao_enabled,
                context.base_snapshot,
                committed,
                tx_hash,
                vm_state,
            )?;
            if huyao_enabled {
                states.mark_vm_state_persisted(tx_hash, vm_state);
            }
            overlay.reset();
            stage_fault(
                &mut outcome.faults,
                dropped_faults,
                fault_limit,
                FaultObservation {
                    transaction_hash: *tx_hash,
                    block_height,
                    block_hash,
                    vm_state: VmState::FAULT,
                    category: fault_category(receipt_exception),
                    gas_consumed: receipt_gas,
                },
            );
        }
        other => {
            return Err(LedgerError::UnexpectedVmState {
                transaction_hash: *tx_hash,
                vm_state: other,
            });
        }
    }
    *replay_port = Some(port);
    Ok(())
}

/// Classifies a faulted run the way the serial loop does: a captured exception is
/// `CaughtVmException`, a bare fault is `VmFault`.
fn fault_category(has_exception: bool) -> FaultCategory {
    if has_exception {
        FaultCategory::CaughtVmException
    } else {
        FaultCategory::VmFault
    }
}

#[inline]
fn record_huyao_tx_rw_write(committed: &mut RwSetTracker, tx_hash: &UInt256) {
    let mut suffix = [0u8; 1 + neo_primitives::UINT256_SIZE];
    suffix[0] = neo_native_contracts::ledger_contract::PREFIX_TRANSACTION;
    suffix[1..].copy_from_slice(tx_hash.as_ref());
    committed.record_write(RwKey::from_contract_and_suffix(LedgerContract::ID, &suffix));
}

fn flush_pending_window_writes(
    base_snapshot: &PersistenceDataCache,
    pending_merges: &mut Vec<Arc<PersistenceDataCache>>,
    pending_huyao_states: &mut Vec<(UInt256, VmState)>,
) -> LedgerResult<()> {
    if !pending_merges.is_empty() {
        base_snapshot.merge_from_children(pending_merges);
        pending_merges.clear();
    }
    if !pending_huyao_states.is_empty() {
        for (tx_hash, vm_state) in pending_huyao_states.drain(..) {
            persist_huyao_transaction_vm_state(base_snapshot, &tx_hash, vm_state)?;
        }
    }
    Ok(())
}

fn record_huyao_transaction_vm_state(
    huyao_enabled: bool,
    base_snapshot: &PersistenceDataCache,
    committed: &mut RwSetTracker,
    tx_hash: &UInt256,
    vm_state: VmState,
) -> LedgerResult<()> {
    if !huyao_enabled || !matches!(vm_state, VmState::HALT | VmState::FAULT) {
        return Ok(());
    }
    persist_huyao_transaction_vm_state(base_snapshot, tx_hash, vm_state)?;
    record_huyao_tx_rw_write(committed, tx_hash);
    Ok(())
}

/// Stages one fault observation, counting overflow instead of allocating.
fn stage_fault(
    faults: &mut Vec<FaultObservation>,
    dropped: &mut u64,
    limit: usize,
    observation: FaultObservation,
) {
    if faults.len() < limit {
        faults.push(observation);
    } else {
        *dropped = dropped.saturating_add(1);
    }
}

/// Executes one block's transactions speculatively and commits the results in order.
///
/// This is the entry point the persistence layer uses when speculative execution is
/// enabled: it is a drop-in alternative to
/// [`neo_ledger::persistence::execute_serially`] with the same inputs and,
/// by construction, the same output.
pub fn parallel_execute_block(
    engines: &dyn EngineFactory,
    context: &TransactionLoopContext<'_>,
    transaction_states: LedgerTransactionStates,
    stats: &Arc<ExecutionStats>,
) -> LedgerResult<TransactionLoopOutcome> {
    ParallelTransactionLoop::new(Arc::clone(stats)).execute(engines, context, transaction_states)
}

fn invalidate_native_caches_if_needed(rw_set: &RwSetTracker, native_cache: &NativeCacheHandle) {
    // ContractManagement = -1, PolicyContract = -7
    const CONTRACT_MANAGEMENT_ID: i32 = -1;
    const POLICY_CONTRACT_ID: i32 = -7;

    let wrote_contract_mgmt = rw_set.wrote_contract(CONTRACT_MANAGEMENT_ID);
    let wrote_policy = rw_set.wrote_contract(POLICY_CONTRACT_ID);
    if wrote_contract_mgmt || wrote_policy {
        native_cache.lock().invalidate_contract_states();
    }
    if wrote_contract_mgmt {
        invalidate_global_contract_metadata_cache();
    }
}
