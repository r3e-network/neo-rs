//! Concrete adapters between `NeoSystem` and the canonical ledger persistence pipeline.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

thread_local! {
    /// Diagnostic-only block classification shared with nested MPT/store sinks.
    /// The guard is installed only when persistence profiling is explicitly enabled.
    static PROFILE_EMPTY_BLOCK: Cell<bool> = const { Cell::new(false) };
}

use super::context::{
    NeoSystemContext, TRANSACTION_EXECUTION_OBSERVATION_RULE_VERSION,
    TRANSACTION_EXECUTION_OBSERVATION_SCHEMA_VERSION, TransactionExecutionExceptionCategory,
    TransactionExecutionObservation, TransactionExecutionStage,
};
use super::core::NeoSystem;
use super::event_bus::SystemEventBus;
use neo_execution::application_engine::execution_strategy::{
    CanonicalVerificationSource, ExecutionMode, ExecutionReport, ExecutionRequest,
    ExecutionStrategy, ExecutionStrategyObserver, execute_application_script,
};
use neo_execution::application_engine::{
    ApplicationEngine, DirectTransferDeclineReason, EngineNativeServices, LedgerTransactionStates,
    TEST_MODE_GAS,
};
use neo_execution::error::{CoreError, CoreResult};
use neo_execution::ledger::ApplicationExecuted;
use neo_execution::ledger::persistence::{
    ApplicationEnginePort, CommitParticipant, DirectFastOpOutcome, EngineFactory, EvidenceSink,
    ExecutionReceipt, FaultCategory, FaultObservation, LedgerError, NativeCacheHandle,
    NativeEnginePort, PersistOptions, PersistenceProfiler, PersistenceStage, RuntimeCacheSink,
    SeededNativeContracts, SnapshotStore, SpeculativeExecution, StoreTransactionPort,
    TransactionLoopStrategy,
};
use neo_mpt::MptProfileSnapshot;
use neo_primitives::time_provider::unix_millis;
use neo_primitives::{CallFlags, TriggerType, UInt160, UInt256, Verifiable};
use neo_protocol::payloads::Block;
use neo_storage::persistence::data_cache::DataCacheConfig;
use neo_storage::persistence::{
    PersistenceDataCache, StoreCommitProfiler, StoreCommitStage, StoreTransaction, store::Store,
};
use neo_vm::VmState;
use parking_lot::Mutex;

mod block_flow;
mod block_vm;
mod empty_fast_path;
mod empty_span_folder;
mod engine_port;
mod fast_path_kernel;
mod hybrid_fast_op;
mod parallel_replay;
mod profile;
mod simple_tx_fast_path;
mod snapshot_store;
pub mod stateless;
#[cfg(test)]
mod tests;
mod transaction;
mod verification_overlay;
mod write_back;

pub(crate) use block_flow::install_state_root_profile_sink;
pub use block_vm::BlockVmActivity;
pub(crate) use empty_fast_path::SingleEmptyFastCache;
pub use empty_span_folder::NcspBatchItem;
pub use parallel_replay::NonStateHandlersSuspendGuard;
pub use profile::{
    EmptyBlockProfileSnapshot, ExecutionProfileSnapshot, ExecutionStats, FastPathStatsSnapshot,
    ParallelExecutionSnapshot,
};
pub(crate) use simple_tx_fast_path::SingleSimpleTxFastCache;
pub use verification_overlay::VerificationOverlay;

/// Resolves a hardfork's effective activation height from precomputed config and
/// policy height tables (shared across fast paths so activation semantics live
/// in one place).
#[inline]
pub(super) fn hardfork_activation_height_precomputed(
    config_hardfork_heights: &[Option<u32>; neo_protocol::Hardfork::COUNT],
    policy_hardfork_heights: &[Option<u32>; neo_protocol::Hardfork::COUNT],
    last_config_managed_height: Option<u32>,
    hardfork: neo_protocol::Hardfork,
    index: u32,
) -> Option<u32> {
    let from_policy = !hardfork.is_config_managed()
        || (index > 0 && last_config_managed_height.is_some_and(|activation| index > activation));
    if !from_policy {
        return config_hardfork_heights[usize::from(hardfork.index())];
    }
    policy_hardfork_heights[usize::from(hardfork.index())]
}

/// Returns whether `hardfork` is active at `index` using precomputed config and
/// policy height tables.
#[inline]
pub(super) fn is_hardfork_enabled_precomputed(
    config_hardfork_heights: &[Option<u32>; neo_protocol::Hardfork::COUNT],
    policy_hardfork_heights: &[Option<u32>; neo_protocol::Hardfork::COUNT],
    last_config_managed_height: Option<u32>,
    hardfork: neo_protocol::Hardfork,
    index: u32,
) -> bool {
    hardfork_activation_height_precomputed(
        config_hardfork_heights,
        policy_hardfork_heights,
        last_config_managed_height,
        hardfork,
        index,
    )
    .is_some_and(|activation| index >= activation)
}

const PROFILE_SNAPSHOT_OPEN: usize = 0;
const PROFILE_TRANSACTION_HASH: usize = 1;
const PROFILE_ON_PERSIST: usize = 2;
const PROFILE_TRANSACTION_LOOP: usize = 3;
const PROFILE_TRANSACTION_VM: usize = 4;
const PROFILE_POST_PERSIST: usize = 5;
const PROFILE_PARTICIPANT_PRECOMMIT: usize = 6;
const PROFILE_STORE_COMMIT: usize = 7;
const PROFILE_RUNTIME_UPDATE: usize = 8;
const PROFILE_POST_COMMIT: usize = 9;
const PROFILE_STATE_CHANGE_EXTRACTION: usize = 10;
const PROFILE_MPT: usize = 11;
const PROFILE_STORE_WRITER_SNAPSHOT_OPEN: usize = 12;
const PROFILE_STORE_CHANGE_APPLICATION: usize = 13;
const PROFILE_STORE_WRITE_BATCH_BUILD: usize = 14;
const PROFILE_STORE_DATABASE_WRITE: usize = 15;
const PROFILE_STORE_CACHE_INVALIDATION: usize = 16;
const PROFILE_MPT_UPDATE: usize = 17;
const PROFILE_MPT_COMMIT: usize = 18;
const PROFILE_MPT_ROOT_HASH: usize = 19;
const PROFILE_MPT_HASH: usize = 20;
const PROFILE_MPT_SERIALIZATION: usize = 21;
const PROFILE_MPT_HASH256: usize = 22;
const PROFILE_MPT_NODE_CACHE: usize = 23;
const PROFILE_MPT_NODE_READ: usize = 24;
const PROFILE_MPT_NODE_DESERIALIZE: usize = 25;
const PROFILE_MPT_NODE_ENCODE: usize = 26;
const PROFILE_MPT_NODE_WRITE: usize = 27;
const PROFILE_STAGE_COUNT: usize = 28;

/// How the profiled persistence stages nest inside one another.
///
/// Every stage in [`ExecutionProfileSnapshot`] is measured where the pipeline
/// already does the work; several of them therefore overlap. Consumers that
/// publish these timings (for example the offline `.acc` import summary) must
/// label the nesting instead of adding stages together, because a sum would
/// count the same wall-clock time more than once:
///
/// - `transaction_vm` runs inside `transaction_loop`;
/// - `state_change_extraction` and `mpt` run inside `participant_precommit`
///   (the state-root staging path);
/// - `store_database_write` runs inside `store_commit` (the chain commit).
///
/// All requested visibilities already exist as stages; no additional timers are
/// needed to observe snapshot creation, OnPersist, the transaction loop,
/// PostPersist, state-root staging, or the chain commit.
pub const PERSISTENCE_STAGE_NESTING: &str = "transaction_vm<transaction_loop; state_change_extraction+mpt<participant_precommit; \
     store_database_write<store_commit";

fn engine_error(error: impl std::fmt::Display) -> LedgerError {
    LedgerError::Engine {
        message: error.to_string(),
    }
}

struct SystemRuntimeCache {
    context: Arc<NeoSystemContext>,
}

impl RuntimeCacheSink for SystemRuntimeCache {
    fn record_block(&self, block: &Block) -> Result<(), String> {
        self.context
            .record_block(block.clone())
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn record_tip(&self, index: u32) {
        self.context.ledger_handle().record_tip(index);
    }

    fn broadcast_block_received(&self, block_hash: neo_primitives::UInt256, block_height: u32) {
        tracing::debug!(
            target: "neo::events",
            %block_hash,
            block_height,
            "block received"
        );
    }
}

struct SystemEvidenceSink {
    context: Arc<NeoSystemContext>,
}

impl EvidenceSink for SystemEvidenceSink {
    fn available_capacity(&self) -> usize {
        self.context.transaction_execution_sink_available_capacity()
    }

    fn try_emit(&self, observation: &FaultObservation) -> bool {
        let observed_at_unix_ms = unix_millis();
        let exception_category = match observation.category {
            FaultCategory::CaughtVmException => {
                TransactionExecutionExceptionCategory::CaughtVmException
            }
            FaultCategory::VmFault => TransactionExecutionExceptionCategory::VmFault,
        };
        self.context
            .try_emit_transaction_execution_observation(TransactionExecutionObservation {
                transaction_hash: observation.transaction_hash,
                block_height: observation.block_height,
                block_hash: observation.block_hash,
                execution_stage: TransactionExecutionStage::Application,
                vm_state: observation.vm_state,
                exception_category,
                gas_consumed: observation.gas_consumed,
                schema_version: TRANSACTION_EXECUTION_OBSERVATION_SCHEMA_VERSION,
                rule_version: TRANSACTION_EXECUTION_OBSERVATION_RULE_VERSION,
                observed_at_unix_ms,
            })
    }

    fn record_dropped(&self, dropped: u64) {
        self.context
            .record_dropped_transaction_execution_observations(
                usize::try_from(dropped).unwrap_or(usize::MAX),
            );
    }
}

#[derive(Default)]
struct RecorderState {
    executions: Vec<ApplicationExecuted>,
    cached_snapshot: Option<Arc<[ApplicationExecuted]>>,
}

struct ExecutionRecorder {
    state: Mutex<RecorderState>,
    event_bus: Option<SystemEventBus>,
    materialize_executed: std::sync::atomic::AtomicBool,
}

impl Default for ExecutionRecorder {
    fn default() -> Self {
        Self {
            state: Mutex::new(RecorderState::default()),
            event_bus: None,
            materialize_executed: std::sync::atomic::AtomicBool::new(true),
        }
    }
}

impl ExecutionRecorder {
    fn with_event_bus(event_bus: SystemEventBus) -> Self {
        Self {
            state: Mutex::new(RecorderState::default()),
            event_bus: Some(event_bus),
            materialize_executed: std::sync::atomic::AtomicBool::new(true),
        }
    }

    fn set_materialize_executed(&self, enabled: bool) {
        self.materialize_executed
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    fn should_materialize_executed(&self) -> bool {
        self.materialize_executed
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Reserves room for the executions of one persisted block.
    ///
    /// A block contributes one record per transaction plus the optional
    /// OnPersist/PostPersist records. Callers that take the executions vector
    /// after every block (per-block receipt capture) would otherwise start from
    /// an empty allocation and grow it several times while moving large
    /// records through the publish path.
    fn reserve_executions(&self, additional: usize) {
        let mut state = self.state.lock();
        state.executions.reserve(additional);
    }

    fn has_event_subscribers(&self) -> bool {
        self.event_bus
            .as_ref()
            .is_some_and(SystemEventBus::has_application_executed_subscribers)
    }

    /// Projects the receipt the canonical serial loop would report for `engine`.
    ///
    /// This performs no bookkeeping: it neither marks the transaction state nor
    /// publishes an observation, so a speculative run can ask for the receipt
    /// before its commit order is known.
    fn receipt(engine: &mut ApplicationEngine) -> ExecutionReceipt {
        let transaction_hash = engine.script_container().and_then(|container| {
            container
                .as_any()
                .downcast_ref::<neo_protocol::payloads::Transaction>()
                .map(neo_protocol::payloads::Transaction::hash)
        });
        ExecutionReceipt {
            trigger: engine.trigger(),
            transaction_hash,
            vm_state: engine.state(),
            gas_consumed: engine.fee_consumed(),
            exception: engine.fault_exception().map(str::to_owned),
        }
    }

    /// Builds the observation record for `engine` and marks the transaction state.
    ///
    /// The returned record is *not* published; callers either [`Self::publish`] it
    /// immediately (serial path) or hold it until the ordered validation releases it
    /// (speculative path), which is what keeps observation order equal to block order.
    fn project(
        &self,
        engine: &mut ApplicationEngine,
        mark_persisted: bool,
    ) -> (ApplicationExecuted, ExecutionReceipt) {
        let transaction = engine.script_container().and_then(|container| {
            container
                .as_any()
                .downcast_ref::<neo_protocol::payloads::Transaction>()
        });
        let transaction_hash = transaction.map(neo_protocol::payloads::Transaction::hash);
        let receipt = ExecutionReceipt {
            trigger: engine.trigger(),
            transaction_hash,
            vm_state: engine.state(),
            gas_consumed: engine.fee_consumed(),
            exception: engine.fault_exception().map(str::to_owned),
        };
        let transaction = transaction.cloned().map(Arc::new);
        if let Some(hash) = receipt.transaction_hash {
            let state = receipt.vm_state;
            if mark_persisted {
                engine.record_transaction_vm_state_persisted(&hash, state);
            } else {
                engine.record_transaction_vm_state(&hash, state);
            }
        }
        // Application engines are reset before reuse, so their result stack can
        // be moved out; native OnPersist engines may be reused for PostPersist
        // in place, which keeps the native result stack carry-over intact.
        let result_stack = if receipt.trigger == TriggerType::Application {
            engine.take_result_stack()
        } else {
            engine.result_stack().to_vec()
        };
        let executed = ApplicationExecuted::new(
            transaction,
            receipt.trigger,
            receipt.vm_state,
            receipt.exception.clone(),
            receipt.gas_consumed,
            result_stack,
            engine.take_notifications(),
            engine.take_logs(),
        );
        (executed, receipt)
    }

    /// Releases one observation record to the event bus and the block snapshot.
    fn publish(&self, executed: ApplicationExecuted) {
        if let Some(event_bus) = self.event_bus.as_ref()
            && event_bus.has_application_executed_subscribers()
        {
            event_bus.publish_application_executed(executed.clone());
        }
        let mut state = self.state.lock();
        state.executions.push(executed);
        state.cached_snapshot = None;
    }

    fn capture(&self, engine: &mut ApplicationEngine) -> ExecutionReceipt {
        self.capture_with_persisted(engine, false)
    }

    fn capture_with_persisted(
        &self,
        engine: &mut ApplicationEngine,
        mark_persisted: bool,
    ) -> ExecutionReceipt {
        if !self.should_materialize_executed() {
            let receipt = Self::receipt(engine);
            if let Some(hash) = receipt.transaction_hash {
                let state = engine.state();
                if mark_persisted {
                    engine.record_transaction_vm_state_persisted(&hash, state);
                } else {
                    engine.record_transaction_vm_state(&hash, state);
                }
            }
            return receipt;
        }
        let (executed, receipt) = self.project(engine, mark_persisted);
        self.publish(executed);
        receipt
    }

    fn snapshot_shared(&self) -> Arc<[ApplicationExecuted]> {
        let mut state = self.state.lock();
        if let Some(cached) = &state.cached_snapshot {
            return Arc::clone(cached);
        }
        let shared = Arc::<[ApplicationExecuted]>::from(state.executions.as_slice());
        state.cached_snapshot = Some(Arc::clone(&shared));
        shared
    }

    fn take_executions(&self) -> Vec<ApplicationExecuted> {
        let mut state = self.state.lock();
        state.cached_snapshot = None;
        std::mem::take(&mut state.executions)
    }

    fn reset_for_next_block(&self) {
        let mut state = self.state.lock();
        state.executions.clear();
        state.cached_snapshot = None;
    }
}

use engine_port::{NativeEnginePool, SystemEngineFactory};
