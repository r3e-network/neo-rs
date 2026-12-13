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
    ApplicationEnginePort, EngineFactory, FaultCategory, FaultObservation, LedgerError,
    LedgerResult, MAX_PENDING_FAULT_OBSERVATIONS_PER_BLOCK, NativeCacheHandle, PersistenceStage,
    SpeculativeExecution, TransactionLoopContext, TransactionLoopOutcome, TransactionLoopStrategy,
    execute_serially, persist_huyao_transaction_vm_state,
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

#[cfg(test)]
mod tests;

use super::persistence::ExecutionStats;

/// Generation every speculative run is stamped with.
///
/// All runs observe the same pre-block snapshot, so they share one generation and
/// validation relies on structural conflict detection rather than versions.
const SPECULATION_GENERATION: u64 = 0;

/// One transaction executed ahead of commit order.
struct SpeculatedTransaction {
    /// Isolated overlay the run wrote into; merged only if the run is accepted.
    overlay: Arc<PersistenceDataCache>,
    /// The engine port, kept alive so the retained observation can be released in order.
    port: Box<dyn ApplicationEnginePort>,
    /// Receipt and read-write set captured by the run.
    execution: SpeculativeExecution,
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
        // Every run observes the same pre-block state token; the ordered phase applies
        // the marks in block order, exactly like the serial loop does.
        let seed = transaction_states.clone();
        let speculations: Vec<Option<SpeculatedTransaction>> = transactions
            .par_iter()
            .map(|transaction| speculate(engines, context, transaction, &seed))
            .collect();

        // A partially speculative block is not a partially committed block: nothing has
        // been merged yet, so the canonical serial loop is a complete fallback.
        if speculations.iter().any(Option::is_none) {
            self.stats.record_parallel_elapsed(started.elapsed());
            return self.run_serially(engines, context, transaction_states);
        }

        self.stats.record_speculative_block();
        self.stats
            .record_speculative_transactions(u64::try_from(transactions.len()).unwrap_or(u64::MAX));

        let result = self.validate(engines, context, transaction_states, speculations);
        self.stats.record_parallel_elapsed(started.elapsed());
        result
    }
}

impl ParallelTransactionLoop {
    /// Commits the speculative runs in block order, replaying whatever conflicts.
    fn validate(
        &self,
        engines: &dyn EngineFactory,
        context: &TransactionLoopContext<'_>,
        transaction_states: LedgerTransactionStates,
        speculations: Vec<Option<SpeculatedTransaction>>,
    ) -> LedgerResult<TransactionLoopOutcome> {
        let block = context.block;
        let block_hash = block.hash();
        let block_height = block.index();
        let fault_limit = context
            .fault_capacity
            .min(MAX_PENDING_FAULT_OBSERVATIONS_PER_BLOCK);

        let mut states = transaction_states;
        let mut committed = RwSetTracker::new_conflict_only(0);
        let mut outcome = TransactionLoopOutcome::default();
        let mut dropped_faults = 0u64;
        let mut replay_overlay: Option<Arc<PersistenceDataCache>> = None;

        for (index, speculation) in speculations.into_iter().enumerate() {
            let tx_hash = context.transaction_hashes[index];
            let transaction = &block.transactions[index];

            debug_assert!(
                committed.read_set().is_empty() && committed.read_prefix_set().is_empty(),
                "committed RwSetTracker only tracks writes"
            );
            let accepted = speculation
                .filter(|candidate| !committed.conflicts_with(&candidate.execution.rw_set));

            let Some(candidate) = accepted else {
                self.stats.record_speculative_conflict();
                self.stats.record_speculative_reexecution();
                let overlay = replay_overlay
                    .get_or_insert_with(|| Arc::new(context.base_snapshot.clone_cache_from_arc()));
                replay_serially(
                    engines,
                    context,
                    overlay,
                    transaction,
                    &tx_hash,
                    &mut states,
                    &mut committed,
                    &mut outcome,
                    fault_limit,
                    &mut dropped_faults,
                    block_hash,
                    block_height,
                )?;
                continue;
            };

            let SpeculatedTransaction {
                overlay,
                mut port,
                execution,
            } = candidate;
            let huyao_enabled = port.is_huyao_enabled();
            let receipt = execution.receipt;
            let receipt_vm_state = receipt.vm_state;
            let receipt_exception = receipt.exception.is_some();
            let receipt_gas = receipt.gas_consumed;

            match receipt_vm_state {
                // Step 10a — HALT: release the observation, then merge the overlay. The
                // publication order matches the serial loop, which captures the receipt
                // before it merges.
                VmState::HALT => {
                    port.publish_capture();
                    // The state token is cumulative across the block, so the mark has to
                    // be applied here, in block order, instead of carrying the engine's
                    // own copy forward.
                    states.mark_vm_state(&tx_hash, receipt_vm_state);
                    if context.detailed {
                        outcome.receipts.push(receipt);
                    }
                    record_huyao_transaction_vm_state(
                        huyao_enabled,
                        context.base_snapshot,
                        &mut committed,
                        &tx_hash,
                        receipt_vm_state,
                    )?;
                    context.base_snapshot.merge_from_child(&overlay);
                    invalidate_native_caches_if_needed(&execution.rw_set, context.native_cache);
                    committed.merge_committed_owned(execution.rw_set);
                }
                // Step 10b — FAULT: the overlay is dropped instead of merged, matching
                // the serial `reset()`. The run's writes never materialise, so they must
                // not enter the committed set either.
                VmState::FAULT => {
                    if let Some(hardfork_name) = port.fault_unknown_hardfork_name() {
                        return Err(LedgerError::UnknownHardforkFault {
                            transaction_hash: tx_hash,
                            hardfork_name,
                        });
                    }
                    port.publish_capture();
                    states.mark_vm_state(&tx_hash, receipt_vm_state);
                    if context.detailed {
                        outcome.receipts.push(receipt);
                    }
                    record_huyao_transaction_vm_state(
                        huyao_enabled,
                        context.base_snapshot,
                        &mut committed,
                        &tx_hash,
                        receipt_vm_state,
                    )?;
                    drop(overlay);
                    stage_fault(
                        &mut outcome.faults,
                        &mut dropped_faults,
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

        outcome.transaction_states = states;
        outcome.dropped_faults = dropped_faults;
        Ok(outcome)
    }
}

/// Executes one transaction against its own overlay of the pre-block snapshot.
///
/// Returns `None` when the run cannot produce a usable speculative result. Any such
/// block falls back to the serial loop; the caller never sees a partial speculation.
fn speculate(
    engines: &dyn EngineFactory,
    context: &TransactionLoopContext<'_>,
    transaction: &Transaction,
    states: &LedgerTransactionStates,
) -> Option<SpeculatedTransaction> {
    let overlay = Arc::new(context.base_snapshot.clone_cache_from_arc());
    // Private cache: see the module-level "Isolation of the native cache" note.
    let native_cache: NativeCacheHandle = Arc::new(Mutex::new(NativeContractsCache::default()));
    let container: Arc<dyn Verifiable> = Arc::new(transaction.clone());

    let mut port = engines
        .open_application(
            container,
            Arc::clone(&overlay),
            Arc::clone(context.block),
            transaction.system_fee(),
            context.seeded,
            &native_cache,
        )
        .ok()?;
    port.set_transaction_states(states.clone());
    port.enable_rw_set_tracking_conflict_only(SPECULATION_GENERATION);
    port.record_policy_init_reads();
    port.load_script(transaction.script().to_vec()).ok()?;

    let started = Instant::now();
    port.execute_allow_fault();
    if let Some(profiler) = context.profiler {
        profiler.record(PersistenceStage::TransactionVm, started.elapsed());
    }
    port.verify_execution().ok()?;

    let execution = port.capture_speculative(context.detailed)?;
    Some(SpeculatedTransaction {
        overlay,
        port,
        execution,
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
    let container: Arc<dyn Verifiable> = Arc::new(transaction.clone());
    let mut port = engines.open_application(
        container,
        Arc::clone(overlay),
        Arc::clone(context.block),
        transaction.system_fee(),
        context.seeded,
        context.native_cache,
    )?;
    port.set_transaction_states(std::mem::take(states));
    port.enable_rw_set_tracking_conflict_only(SPECULATION_GENERATION);
    port.record_policy_init_reads();
    port.load_script(transaction.script().to_vec())?;

    let started = Instant::now();
    let vm_state = port.execute_allow_fault();
    if let Some(profiler) = context.profiler {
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
    committed.record_write(RwKey::new(
        LedgerContract::new()
            .transaction_storage_key(tx_hash)
            .to_array(),
    ));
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
