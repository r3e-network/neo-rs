//! DAG-partitioned Block-STM speculative parallel transaction execution.
//!
//! All parallel execution in `neo-rs` routes through the single authoritative
//! scheduler [`BlockStmTransactionLoop`] (`block_stm`), which combines static
//! conflict-graph DAG partitioning ([`DagPartition`]) with a 32-shard
//! multi-version validation table ([`MvMemory`]).
//!
//! This module owns the shared speculation window helpers (`replay_serially`,
//! `flush_pending_window_writes`, `invalidate_native_caches_if_needed`, fault
//! staging, and `HF_Huyao` tx-VMState helpers) used by `block_stm`.

use std::sync::Arc;
use std::time::Instant;

use neo_execution::LedgerContract;
use neo_execution::application_engine::{
    LedgerTransactionStates, invalidate_global_contract_metadata_cache,
};
use neo_execution::ledger::persistence::{
    ApplicationEnginePort, BlockTransactionView, EngineFactory, FaultCategory, FaultObservation,
    LedgerError, LedgerResult, NativeCacheHandle, PersistenceStage, SpeculativeExecution,
    TransactionLoopContext, TransactionLoopOutcome, persist_huyao_transaction_vm_state,
};
use neo_primitives::{UInt256, Verifiable};
use neo_protocol::payloads::Transaction;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::{RwKey, RwSetTracker, VmState};

pub(crate) mod block_stm;
#[cfg(test)]
mod block_stm_tests;
pub(crate) mod dag_partition;
pub(crate) mod mv_memory;
mod prewarm;
#[cfg(test)]
mod tests;

pub use block_stm::{BlockStmTransactionLoop, block_stm_execute_block};
pub use dag_partition::{DagPartition, TxFootprint};
pub use mv_memory::MvMemory;

use super::persistence::ExecutionStats;

/// Generation every speculative run is stamped with.
const SPECULATION_GENERATION: u64 = 0;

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
}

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
    let mut fast_rw = RwSetTracker::new_conflict_only(SPECULATION_GENERATION);
    if let Some(fast) = engines.try_execute_direct_fast_op(
        transaction,
        tx_hash,
        &container,
        context.base_snapshot,
        context.block,
        context.native_cache,
        context.detailed,
        false,
        Some(&mut fast_rw),
    )? {
        record_huyao_transaction_vm_state(
            fast.huyao_enabled,
            context.base_snapshot,
            committed,
            tx_hash,
            fast.vm_state,
        )?;
        if fast.huyao_enabled {
            states.mark_vm_state_persisted(tx_hash, fast.vm_state);
        } else {
            states.mark_vm_state(tx_hash, fast.vm_state);
        }
        if context.detailed {
            outcome.receipts.push(fast.receipt);
        }
        committed.merge_committed_owned(fast_rw);
        return Ok(());
    }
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

#[allow(clippy::too_many_arguments)]
fn run_tx_serially(
    engines: &dyn EngineFactory,
    context: &TransactionLoopContext<'_>,
    overlay: &Arc<PersistenceDataCache>,
    serial_port: &mut Option<Box<dyn ApplicationEnginePort>>,
    tx_index: usize,
    transaction: &Transaction,
    tx_hash: &UInt256,
    states: &mut LedgerTransactionStates,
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
    if let Some(fast) = engines.try_execute_direct_fast_op(
        transaction,
        tx_hash,
        &container,
        context.base_snapshot,
        context.block,
        context.native_cache,
        context.detailed,
        false,
        None,
    )? {
        let huyao_persisted = fast.huyao_enabled && fast.vm_state == VmState::HALT;
        if huyao_persisted {
            persist_huyao_transaction_vm_state(context.base_snapshot, tx_hash, fast.vm_state)?;
        }
        if huyao_persisted {
            states.mark_vm_state_persisted(tx_hash, fast.vm_state);
        } else {
            states.mark_vm_state(tx_hash, fast.vm_state);
        }
        if context.detailed {
            outcome.receipts.push(fast.receipt);
        }
        return Ok(());
    }
    let reused = serial_port.take().and_then(|mut existing| {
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
    let script = transaction.script();
    port.load_script_ref(script)?;

    let started = context.profiler.map(|_| Instant::now());
    let vm_state = port.execute_allow_fault_with_script(script);
    if let (Some(profiler), Some(started)) = (context.profiler, started) {
        profiler.record(PersistenceStage::TransactionVm, started.elapsed());
    }
    port.verify_execution()?;

    let huyao_enabled = port.is_huyao_enabled();
    let huyao_persisted = huyao_enabled && matches!(vm_state, VmState::HALT | VmState::FAULT);
    if huyao_persisted {
        persist_huyao_transaction_vm_state(context.base_snapshot, tx_hash, vm_state)?;
    }
    if context.detailed {
        let receipt = port.execution_receipt_with_persisted_vm_state(huyao_persisted);
        outcome.receipts.push(receipt);
    } else if huyao_persisted {
        port.record_transaction_vm_state_persisted(tx_hash, vm_state);
    } else {
        port.record_transaction_vm_state(tx_hash, vm_state);
    }
    let receipt_exception = port.fault_exception().is_some();
    let receipt_gas = port.fee_consumed();
    *states = port.take_transaction_states();

    match vm_state {
        VmState::HALT => {
            const CONTRACT_MANAGEMENT_ID: i32 = -1;
            const POLICY_CONTRACT_ID: i32 = -7;
            if overlay.has_pending_contract_writes(CONTRACT_MANAGEMENT_ID) {
                context.native_cache.lock().invalidate_contract_states();
                invalidate_global_contract_metadata_cache();
            } else if overlay.has_pending_contract_writes(POLICY_CONTRACT_ID) {
                context.native_cache.lock().invalidate_contract_states();
            }
            context.base_snapshot.merge_from_child(overlay);
        }
        VmState::FAULT => {
            if let Some(hardfork_name) = port.fault_unknown_hardfork_name() {
                return Err(LedgerError::UnknownHardforkFault {
                    transaction_hash: *tx_hash,
                    hardfork_name,
                });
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
    *serial_port = Some(port);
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
    suffix[0] = neo_execution::ledger_contract::PREFIX_TRANSACTION;
    suffix[1..].copy_from_slice(tx_hash.as_ref());
    committed.record_write(RwKey::from_contract_and_suffix(LedgerContract::ID, &suffix));
}

fn flush_pending_window_writes(
    engines: &dyn EngineFactory,
    base_snapshot: &PersistenceDataCache,
    pending_merges: &mut Vec<Arc<PersistenceDataCache>>,
    pending_huyao_states: &mut Vec<(UInt256, VmState)>,
) -> LedgerResult<()> {
    if !pending_merges.is_empty() {
        base_snapshot.merge_from_children(pending_merges);
        for overlay in pending_merges.drain(..) {
            engines.recycle_child_overlay(overlay);
        }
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
