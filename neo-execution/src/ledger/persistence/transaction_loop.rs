//! Step 10 extension point: the per-transaction application loop.
//!
//! The canonical pipeline always executes transactions **serially** in block order
//! ([`execute_serially`]). This module exposes the loop as an inverted port so a
//! scheduler that reorders *execution* while preserving *commit order* can supply an
//! alternative implementation without the ledger knowing anything about it.
//!
//! # Determinism contract
//!
//! A [`TransactionLoopStrategy`] must produce results that are indistinguishable from
//! [`execute_serially`]:
//!
//! * the merged base snapshot after the loop is byte-identical,
//! * the transaction state token records the same per-transaction VM states,
//! * detailed receipts are emitted in block order,
//! * staged [`FaultObservation`]s carry the same hashes, categories and gas.
//!
//! The ledger does not verify those properties; it only sequences the outcome. Keeping
//! the serial loop here (instead of inside the pipeline body) means the strategy and the
//! fallback share one implementation of the canonical semantics.

use super::engine_port::{
    ApplicationEnginePort, EngineFactory, NativeCacheHandle, SeededNativeContracts,
};
use super::error::{LedgerError, LedgerResult};
use super::evidence::{FaultCategory, FaultObservation, FaultObservationBuffer};
use super::profile::StageTimer;
use super::profile::{PersistenceProfiler, PersistenceStage};
use super::receipt::ExecutionReceipt;
use crate::application_engine::LedgerTransactionStates;
use neo_primitives::{UInt256, Verifiable};
use neo_protocol::payloads::Block;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::VmState;
use std::sync::Arc;

/// Immutable inputs of step 10.
///
/// Every field is borrowed from the surrounding pipeline body: a strategy may read
/// them freely, including from worker threads, but never owns the block, the overlay
/// or the shared native cache.
pub struct TransactionLoopContext<'a> {
    /// The block being persisted, already projected into an `Arc`.
    pub block: &'a Arc<Block>,
    /// Pre-computed transaction hashes, one per transaction, in block order.
    pub transaction_hashes: &'a [UInt256],
    /// Base overlay that accumulates the block's committed state (step 4).
    pub base_snapshot: &'a Arc<PersistenceDataCache>,
    /// Native-only contract states seeded by `OnPersist` (step 8).
    pub seeded: &'a SeededNativeContracts,
    /// Shared native-contracts cache threaded from `OnPersist` (step 8).
    pub native_cache: &'a NativeCacheHandle,
    /// Whether the pipeline emits detailed receipts for this block (step 1).
    pub detailed: bool,
    /// Staging capacity available to the fault-evidence sink (step 2).
    pub fault_capacity: usize,
    /// Optional observation-only stage profiler.
    pub profiler: Option<&'a dyn PersistenceProfiler>,
}

impl std::fmt::Debug for TransactionLoopContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransactionLoopContext")
            .field("block", &self.block)
            .field("transaction_hashes", &self.transaction_hashes)
            .field("detailed", &self.detailed)
            .field("fault_capacity", &self.fault_capacity)
            .field("has_profiler", &self.profiler.is_some())
            .finish_non_exhaustive()
    }
}

/// Everything step 10 hands back to the pipeline.
#[derive(Default)]
pub struct TransactionLoopOutcome {
    /// The transaction state token to install on the `PostPersist` engine (step 11).
    pub transaction_states: LedgerTransactionStates,
    /// Detailed receipts in block order; empty when receipts are suppressed.
    pub receipts: Vec<ExecutionReceipt>,
    /// Fault observations in block order, already bounded by `fault_capacity`.
    pub faults: Vec<FaultObservation>,
    /// Observations the loop had to drop because the staging buffer was full.
    pub dropped_faults: u64,
}

impl std::fmt::Debug for TransactionLoopOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransactionLoopOutcome")
            .field("receipts", &self.receipts)
            .field("faults", &self.faults)
            .field("dropped_faults", &self.dropped_faults)
            .finish_non_exhaustive()
    }
}

/// Alternative step 10 implementations, e.g. a speculative parallel scheduler.
///
/// Implementations must be usable from the persistence thread only; `Send + Sync`
/// keeps the port usable behind a shared reference.
pub trait TransactionLoopStrategy: Send + Sync {
    /// Executes every transaction of `context.block`.
    ///
    /// `transaction_states` is the token taken from the `OnPersist` engine (step 9).
    /// Any `Err` aborts the whole block persist before the store commit, exactly like
    /// the serial loop.
    fn execute(
        &self,
        engines: &dyn EngineFactory,
        context: &TransactionLoopContext<'_>,
        transaction_states: LedgerTransactionStates,
    ) -> LedgerResult<TransactionLoopOutcome>;

    /// Notifies the strategy when an empty block reuses the `OnPersist` engine for
    /// `PostPersist` and skips step 10.
    fn on_empty_block_skipped(&self) {}
}

/// Borrowed view over one transaction of an immutable persisted block.
///
/// The persistence loop hands the engine an `Arc<dyn Verifiable>` per transaction;
/// this view avoids deep-cloning the transaction's script/witness vectors while
/// preserving `as_any()` downcasts to `Transaction`.
#[derive(Debug)]
pub struct BlockTransactionView {
    block: Arc<Block>,
    index: usize,
}

impl BlockTransactionView {
    /// Creates a borrowed view over `block.transactions[index]`.
    #[inline]
    #[must_use]
    pub fn new(block: Arc<Block>, index: usize) -> Self {
        Self { block, index }
    }

    #[inline]
    fn transaction(&self) -> &neo_protocol::payloads::Transaction {
        &self.block.transactions[self.index]
    }
}

impl Verifiable for BlockTransactionView {
    fn verify(&self) -> bool {
        Verifiable::verify(self.transaction())
    }

    fn hash(&self) -> neo_primitives::PrimitiveResult<UInt256> {
        Verifiable::hash(self.transaction())
    }

    fn hash_data(&self) -> Vec<u8> {
        Verifiable::hash_data(self.transaction())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self.transaction()
    }
}

/// The canonical serial loop: one shared child overlay, strictly block order.
///
/// This is the reference implementation. It is unchanged from the original inlined
/// pipeline body: `set_transaction_states`, `load_script`, `execute_allow_fault`,
/// `verify_execution`, receipt-or-VM-state, `take_transaction_states`, then dispose by
/// VM state (`HALT` merge, `FAULT` reset + observation, anything else aborts).
pub fn execute_serially(
    engines: &dyn EngineFactory,
    context: &TransactionLoopContext<'_>,
    transaction_states: LedgerTransactionStates,
) -> LedgerResult<TransactionLoopOutcome> {
    let block = context.block;
    let block_hash = block.hash();
    let block_height = block.index();
    let mut outcome = TransactionLoopOutcome::default();

    if block.transactions.is_empty() {
        outcome.transaction_states = transaction_states;
        return Ok(outcome);
    }
    if context.detailed {
        outcome.receipts.reserve(block.transactions.len());
    }

    let mut fault_buffer = FaultObservationBuffer::for_available_capacity(context.fault_capacity);
    let mut tx_overlay: Option<Arc<PersistenceDataCache>> = None;
    let mut app_slot: Option<Box<dyn ApplicationEnginePort>> = None;
    let mut states_opt = Some(transaction_states);
    for (index, (tx, tx_hash)) in block
        .transactions
        .iter()
        .zip(context.transaction_hashes)
        .enumerate()
    {
        let container: Arc<dyn Verifiable> = Arc::new(BlockTransactionView {
            block: Arc::clone(block),
            index,
        });
        // Hybrid-block transaction-level native fast-op: execute eligible simple
        // transactions directly on `base_snapshot` without allocating or resetting
        // an `ApplicationEngine` or child overlay, even inside mixed smart-contract blocks.
        if let Some(fast) = {
            let _stage = StageTimer::new(context.profiler, PersistenceStage::TransactionVm);
            engines.try_execute_direct_fast_op(
                tx,
                tx_hash,
                &container,
                context.base_snapshot,
                block,
                context.native_cache,
                context.detailed,
                false,
                None,
            )?
        } {
            let huyao_persisted = fast.huyao_enabled && fast.vm_state == VmState::HALT;
            if huyao_persisted {
                persist_huyao_transaction_vm_state(context.base_snapshot, tx_hash, fast.vm_state)?;
            }
            if let Some(app) = app_slot.as_mut() {
                if huyao_persisted {
                    app.record_transaction_vm_state_persisted(tx_hash, fast.vm_state);
                } else {
                    app.record_transaction_vm_state(tx_hash, fast.vm_state);
                }
            } else if let Some(states) = states_opt.as_mut() {
                if huyao_persisted {
                    states.mark_vm_state_persisted(tx_hash, fast.vm_state);
                } else {
                    states.mark_vm_state(tx_hash, fast.vm_state);
                }
            }
            if context.detailed {
                outcome.receipts.push(fast.receipt);
            }
            continue;
        }
        let tx_overlay = tx_overlay
            .get_or_insert_with(|| engines.acquire_child_overlay(context.base_snapshot));
        let reused = app_slot.as_mut().is_some_and(|app| {
            app.try_reset_for_next_transaction(
                Arc::clone(&container),
                tx.system_fee(),
                context.seeded,
            )
        });
        if !reused {
            if let Some(mut old_app) = app_slot.take() {
                states_opt = Some(old_app.take_transaction_states());
            }
            let mut app = engines.open_application(
                container,
                Arc::clone(tx_overlay),
                Arc::clone(block),
                tx.system_fee(),
                context.seeded,
                context.native_cache,
            )?;
            app.set_transaction_states(states_opt.take().expect("transaction states present"));
            app_slot = Some(app);
        }
        let app = app_slot.as_mut().expect("application engine present");
        debug_assert!(
            app.execution_deadline().is_none(),
            "deterministic block transaction execution must never carry a wall-clock deadline"
        );
        let script = tx.script();
        app.load_script_ref(script)?;
        let vm_state = {
            let _stage = StageTimer::new(context.profiler, PersistenceStage::TransactionVm);
            app.execute_allow_fault_with_script(script)
        };
        app.verify_execution()?;
        let huyao_enabled = app.is_huyao_enabled();
        let huyao_persisted = huyao_enabled && matches!(vm_state, VmState::HALT | VmState::FAULT);
        if huyao_persisted {
            persist_huyao_transaction_vm_state(context.base_snapshot, tx_hash, vm_state)?;
        }
        if context.detailed {
            let receipt = app.execution_receipt_with_persisted_vm_state(huyao_persisted);
            outcome.receipts.push(receipt);
        } else if huyao_persisted {
            app.record_transaction_vm_state_persisted(tx_hash, vm_state);
        } else {
            // Record the VM state unconditionally even without a detailed receipt.
            app.record_transaction_vm_state(tx_hash, vm_state);
        }
        match vm_state {
            // Step 10a — HALT: merge the child overlay into the base snapshot.
            VmState::HALT => {
                context.base_snapshot.merge_from_child(tx_overlay);
            }
            // Step 10b — FAULT: reset the overlay and stage a bounded observation.
            VmState::FAULT => {
                // C# v3.11.2: `Blockchain.Persist` rethrows
                // `UnknownHardforkException` out of the faulted transaction, so
                // an outdated node stops following the chain instead of
                // recording divergent state. Aborting with a typed error before
                // any commit side effect is the Rust equivalent.
                if let Some(hardfork_name) = app.fault_unknown_hardfork_name() {
                    return Err(LedgerError::UnknownHardforkFault {
                        transaction_hash: *tx_hash,
                        hardfork_name: hardfork_name.clone(),
                    });
                }
                tx_overlay.reset();
                let category = if app.fault_exception().is_some() {
                    FaultCategory::CaughtVmException
                } else {
                    FaultCategory::VmFault
                };
                fault_buffer.push(FaultObservation {
                    transaction_hash: *tx_hash,
                    block_height,
                    block_hash,
                    vm_state: VmState::FAULT,
                    category,
                    gas_consumed: app.fee_consumed(),
                });
            }
            // Step 10c — any other VM state aborts before any commit side effect.
            other => {
                return Err(LedgerError::UnexpectedVmState {
                    transaction_hash: *tx_hash,
                    vm_state: other,
                });
            }
        }
    }
    outcome.transaction_states = app_slot
        .as_mut()
        .map(|app| app.take_transaction_states())
        .or(states_opt)
        .unwrap_or_else(|| LedgerTransactionStates::new(Vec::new()));
    outcome.faults = fault_buffer.observations;
    outcome.dropped_faults = fault_buffer.dropped;
    drop(app_slot);
    if let Some(overlay) = tx_overlay {
        engines.recycle_child_overlay(overlay);
    }
    Ok(outcome)
}

/// Under `HF_Huyao`, C# `Blockchain.Persist` immediately writes the executed
/// transaction's `VMState` into `LedgerContract`'s transaction record on the outer
/// block snapshot (`base_snapshot`), even when the transaction faulted, so later
/// transactions in the same block observe it.
pub fn persist_huyao_transaction_vm_state(
    snapshot: &PersistenceDataCache,
    tx_hash: &UInt256,
    vm_state: VmState,
) -> LedgerResult<()> {
    crate::LedgerContract::update_transaction_vm_state_static(snapshot, tx_hash, vm_state).map_err(
        |err| LedgerError::Engine {
            message: err.to_string(),
        },
    )
}
