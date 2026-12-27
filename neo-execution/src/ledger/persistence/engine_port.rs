//! Engine ports consumed by the ledger persistence operation.
//!
//! The ledger never constructs a concrete `ApplicationEngine`. It drives execution
//! through three inverted ports:
//!
//! * [`EngineFactory`] — opens the native and application engine ports over a supplied
//!   snapshot (steps 6, 10, 11). The `neo-system`/`neo-smart-contract` adapter supplies
//!   the concrete implementation, injecting the engine-owned native services
//!   (`EngineNativeServices`, `NativeStateReader`, `WitnessHashResolver`, ordered
//!   `NativeRegistry`) established by task-88.
//! * [`NativeEnginePort`] — the `OnPersist`/`PostPersist` native execution surface.
//! * [`ApplicationEnginePort`] — the per-transaction application execution surface.
//!
//! # Dependency direction (task-102 L.1 decision A)
//!
//! `neo-ledger` holds a *type-only* edge to `neo-smart-contract` for the canonical
//! state token [`LedgerTransactionStates`] and the shared native seed handles
//! ([`SeededNativeContracts`], [`NativeCacheHandle`]). There is no `ledger → core /
//! system / p2p / mempool / native` reverse edge: the ledger names no concrete
//! `NativeContract`, builds no native registry, and constructs no `ApplicationEngine`.
//!
//! # Alignment (handoff: task-96 / task-89)
//!
//! The exact `neo-smart-contract` paths for `NativeContractsCache`, `ContractState` and
//! the `parking_lot::Mutex` cache handle are owned by task-96's in-flight engine
//! migration. The type names below follow the task-102 contract; if task-96 exposes a
//! different final path, these three `use` lines are the single reconciliation point and
//! must be aligned by 89/96 without changing the port method shapes.

use super::error::LedgerError;
use super::receipt::ExecutionReceipt;
use crate::application_engine::{LedgerTransactionStates, NativeContractsCache};
use neo_primitives::{UInt256, Verifiable};
use neo_protocol::payloads::Block;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::{RwSetTracker, VmState};
use parking_lot::Mutex;
use std::sync::Arc;

/// Native contract states seeded from the `OnPersist` engine into child engines
/// (step 8). Backed by an immutable `Arc<FxHashMap>` so cloning per transaction
/// is a single atomic refcount increment.
pub type SeededNativeContracts = crate::application_engine::SharedContractMap;

/// Opaque handle to the shared native-contracts cache threaded from the `OnPersist`
/// engine into every child engine (step 8).
pub type NativeCacheHandle = Arc<Mutex<NativeContractsCache>>;

/// Outcome of a zero-`ApplicationEngine` transaction-level native fast-op
/// executed inside a mixed block under `ExecutionMode::Auto`.
pub struct DirectFastOpOutcome {
    /// Terminal VM state (`VmState::HALT` for fast-op completions).
    pub vm_state: VmState,
    /// Whether ProtocolSettings enables Huyao transaction-state persistence at this height.
    pub huyao_enabled: bool,
    /// Pure receipt projected for this transaction.
    pub receipt: ExecutionReceipt,
    /// Deferred observation publisher for speculative runs so `ApplicationExecuted`
    /// is emitted strictly in block commit order.
    pub pending_publish: Option<Box<dyn FnOnce() + Send>>,
}

impl std::fmt::Debug for DirectFastOpOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectFastOpOutcome")
            .field("vm_state", &self.vm_state)
            .field("huyao_enabled", &self.huyao_enabled)
            .field("receipt", &self.receipt)
            .field("has_pending_publish", &self.pending_publish.is_some())
            .finish()
    }
}

/// One captured speculative execution: the pure receipt plus its read-write set.
///
/// A speculative scheduler runs transactions ahead of the commit order and only needs
/// two things back from each run: the receipt the serial path would have produced, and
/// the read-write set that decides whether the run may be committed as-is or has to be
/// replayed against the committed state.
///
/// The scheduler adapter keeps any richer observation record (for example the
/// `neo-system` `ApplicationExecuted` payload) on its own side; this struct stays
/// ledger-neutral.
#[derive(Debug)]
pub struct SpeculativeExecution {
    /// The receipt the serial path would have projected for this transaction.
    pub receipt: ExecutionReceipt,
    /// Storage reads/writes, range reads and event keys recorded by the run.
    pub rw_set: RwSetTracker,
    /// Whether ProtocolSettings enables Huyao transaction-state persistence at this height.
    pub huyao_enabled: bool,
    /// Unknown hardfork name if `Policy.activateHardfork` raised an unknown-hardfork fault.
    pub unknown_hardfork_fault: Option<String>,
}

/// `OnPersist`/`PostPersist` native execution port (steps 6, 11).
///
/// The port owns the engine's native services and the `LedgerTransactionStates` token;
/// the ledger only sequences the canonical calls and projects an [`ExecutionReceipt`].
pub trait NativeEnginePort: Send {
    /// Runs the `OnPersist` native hooks (step 6).
    fn native_on_persist(&mut self) -> Result<(), LedgerError>;

    /// Runs the `PostPersist` native hooks (step 11).
    fn native_post_persist(&mut self) -> Result<(), LedgerError>;

    /// Records that the native persist hooks completed without fault (steps 6, 11).
    fn record_native_persist_success(&mut self);

    /// Installs the carried ledger transaction state set (step 11).
    fn set_transaction_states(&mut self, states: LedgerTransactionStates);

    /// Takes the ledger transaction state set, defaulting to empty when absent
    /// (steps 9, 11).
    fn take_transaction_states(&mut self) -> LedgerTransactionStates;

    /// Returns the native-only seeded contract states for child engines (step 8).
    fn seed_native_contracts(&self) -> SeededNativeContracts;

    /// Returns the shared native-contracts cache handle for child engines (step 8).
    fn native_cache_handle(&self) -> NativeCacheHandle;

    /// Projects the pure execution receipt for this native engine (steps 7, 11).
    fn execution_receipt(&mut self) -> ExecutionReceipt;

    /// Optionally reuses this `OnPersist` engine directly for `PostPersist` when a block has
    /// zero transactions. Implementations that do not support reuse return `Some(states)` so the
    /// caller opens a dedicated `PostPersist` engine as usual.
    fn try_transition_to_post_persist(
        &mut self,
        states: LedgerTransactionStates,
    ) -> Option<LedgerTransactionStates> {
        Some(states)
    }
}

/// Per-transaction application execution port (step 10).
pub trait ApplicationEnginePort: Send {
    /// Loads the transaction script with `CallFlags::ALL` (step 10).
    fn load_script(&mut self, script: Vec<u8>) -> Result<(), LedgerError>;

    /// Loads the transaction script from a borrowed slice, allowing fast-path
    /// ports to avoid cloning the script buffer unless canonical fallback runs.
    fn load_script_ref(&mut self, script: &[u8]) -> Result<(), LedgerError> {
        self.load_script(script.to_vec())
    }

    /// Executes the loaded script, tolerating a VM fault (step 10).
    fn execute_allow_fault(&mut self) -> VmState;

    /// Executes a script previously prepared via [`Self::load_script_ref`],
    /// passing the borrowed script bytes for deferred canonical fallback.
    fn execute_allow_fault_with_script(&mut self, _script: &[u8]) -> VmState {
        self.execute_allow_fault()
    }

    /// Checks any optional dual-execution verification before overlay merge.
    /// Implementations without a verification engine retain the canonical no-op.
    fn verify_execution(&self) -> Result<(), LedgerError> {
        Ok(())
    }

    /// Records the transaction's VM state unconditionally, even when detailed receipts
    /// are suppressed during fast-sync/import (step 10).
    fn record_transaction_vm_state(&mut self, transaction_hash: &UInt256, vm_state: VmState);

    /// Records the transaction's VM state and notes it was already persisted to the
    /// outer block snapshot under `HF_Huyao`.
    fn record_transaction_vm_state_persisted(
        &mut self,
        transaction_hash: &UInt256,
        vm_state: VmState,
    ) {
        self.record_transaction_vm_state(transaction_hash, vm_state);
    }

    /// Installs the carried ledger transaction state set (step 10).
    fn set_transaction_states(&mut self, states: LedgerTransactionStates);

    /// Takes the ledger transaction state set, defaulting to empty when absent
    /// (step 10).
    fn take_transaction_states(&mut self) -> LedgerTransactionStates;

    /// Optionally resets this engine port in place for the next transaction in the same
    /// persisting block, retaining `LedgerTransactionStates` when successful.
    fn try_reset_for_next_transaction(
        &mut self,
        _container: Arc<dyn Verifiable>,
        _system_fee: i64,
        _seeded: &SeededNativeContracts,
    ) -> bool {
        false
    }

    /// Optionally resets a worker-local engine port in place for the next speculative
    /// transaction in the same wave, swapping to a fresh isolated `snapshot` overlay.
    fn try_reset_for_next_speculation(
        &mut self,
        _container: Arc<dyn Verifiable>,
        _snapshot: Arc<PersistenceDataCache>,
        _system_fee: i64,
        _seeded: &SeededNativeContracts,
    ) -> bool {
        false
    }

    /// Variant of [`Self::try_reset_for_next_speculation`] that also rebinds
    /// the worker engine's native-contract cache handle for per-component isolation.
    fn try_reset_for_next_speculation_with_cache(
        &mut self,
        _container: Arc<dyn Verifiable>,
        _snapshot: Arc<PersistenceDataCache>,
        _system_fee: i64,
        _seeded: &SeededNativeContracts,
        _native_cache: &NativeCacheHandle,
    ) -> bool {
        false
    }

    /// Returns the active wall-clock execution deadline, if any.
    /// Deterministic block persistence requires this to remain `None`.
    fn execution_deadline(&mut self) -> Option<std::time::Instant> {
        None
    }

    /// Returns whether ProtocolSettings enables Huyao transaction-state persistence (step 10).
    ///
    /// Starting from `HF_Huyao`, C# `Blockchain.Persist` immediately persists each
    /// transaction's executed `VMState` on the outer block snapshot even on `FAULT`.
    fn is_huyao_enabled(&self) -> bool {
        false
    }

    /// GAS/fee consumed by the execution (step 10b evidence staging).
    fn fee_consumed(&self) -> i64;

    /// Captured fault exception message, if any (step 10b classification).
    fn fault_exception(&self) -> Option<String>;

    /// Returns the unknown-hardfork name behind the current fault, when the run
    /// carried the C# v3.11.2 unknown-hardfork fault raised by
    /// `Policy.activateHardfork`. The ledger aborts persistence on it (the C#
    /// `Blockchain.Persist` rethrow); ports without native dispatch retain the
    /// default `None`.
    fn fault_unknown_hardfork_name(&self) -> Option<String> {
        None
    }

    /// Projects the pure execution receipt for this transaction engine (step 10).
    fn execution_receipt(&mut self) -> ExecutionReceipt;

    /// Projects the execution receipt and records the transaction VM state in the
    /// same step, marking it persisted into the outer block snapshot when
    /// `persisted` is true. Ports that materialize receipts through a recorder
    /// override this to avoid recording the state twice.
    fn execution_receipt_with_persisted_vm_state(&mut self, persisted: bool) -> ExecutionReceipt {
        let receipt = self.execution_receipt();
        if persisted && let Some(hash) = receipt.transaction_hash {
            self.record_transaction_vm_state_persisted(&hash, receipt.vm_state);
        }
        receipt
    }

    /// Enables read-write set recording positioned at `generation`.
    ///
    /// Speculative schedulers call this before `load_script` so the engine records what
    /// the transaction observed. The default is a no-op: the canonical serial loop never
    /// asks for a read-write set and therefore never pays for one.
    fn enable_rw_set_tracking_at_generation(&mut self, _generation: u64) {}

    /// Enables conflict-only read-write set recording without per-key version maps.
    fn enable_rw_set_tracking_conflict_only(&mut self, generation: u64) {
        self.enable_rw_set_tracking_at_generation(generation);
    }

    /// Records constructor-time `PolicyContract` reads when RW-set tracking is
    /// enabled after [`ApplicationEnginePort`] construction.
    fn record_policy_init_reads(&self) {}

    /// Captures the run as a [`SpeculativeExecution`] without publishing it.
    ///
    /// The adapter must retain whatever it would have published so
    /// [`Self::publish_capture`] can release it later in block order. Returns `None` when
    /// the port cannot produce a read-write set, which tells the caller to fall back to
    /// the serial loop.
    fn capture_speculative(&mut self, _detailed: bool) -> Option<SpeculativeExecution> {
        None
    }

    /// Releases the record retained by [`Self::capture_speculative`].
    ///
    /// Called exactly once per successful capture, during ordered validation, so an
    /// out-of-order speculative run never leaks an out-of-order observation.
    fn publish_capture(&mut self) {}

    /// Returns whether this port retained an unpublished `ApplicationExecuted`
    /// record from [`Self::capture_speculative`] and therefore must be kept
    /// alive until ordered validation calls [`Self::publish_capture`].
    fn has_pending_capture(&self) -> bool {
        false
    }

    /// Takes ownership of the unpublished capture publisher closure so the
    /// engine port itself can be recycled immediately across worker threads.
    fn take_pending_capture_publisher(&mut self) -> Option<Box<dyn FnOnce() + Send>> {
        None
    }
}

/// Opens the native and application engine ports over a supplied snapshot.
///
/// The three openers map one-to-one onto the canonical engine constructors used by the
/// legacy pipeline: `OnPersist` (unseeded), `Application` (seeded, per-transaction) and
/// `PostPersist` (seeded). The concrete implementation injects the task-88 engine-owned
/// native services and consumes them last, preserving the existing constructor ordering.
pub trait EngineFactory: Send + Sync {
    /// Opens the `OnPersist` native engine over the base snapshot (step 6).
    fn open_on_persist(
        &self,
        snapshot: Arc<PersistenceDataCache>,
        block: Arc<Block>,
    ) -> Result<Box<dyn NativeEnginePort>, LedgerError>;

    /// Opens a per-transaction application engine over the shared child overlay
    /// (step 10).
    fn open_application(
        &self,
        container: Arc<dyn Verifiable>,
        snapshot: Arc<PersistenceDataCache>,
        block: Arc<Block>,
        system_fee: i64,
        seeded: &SeededNativeContracts,
        cache: &NativeCacheHandle,
    ) -> Result<Box<dyn ApplicationEnginePort>, LedgerError>;

    /// Opens the `PostPersist` native engine over the merged base snapshot (step 11).
    fn open_post_persist(
        &self,
        snapshot: Arc<PersistenceDataCache>,
        block: Arc<Block>,
        seeded: &SeededNativeContracts,
        cache: &NativeCacheHandle,
    ) -> Result<Box<dyn NativeEnginePort>, LedgerError>;

    /// Attempts to execute a single eligible transaction directly against `snapshot`
    /// without instantiating an `ApplicationEngine` or child overlay (hybrid-block
    /// transaction-level native fast-op).
    ///
    /// Returns `Ok(Some(outcome))` ONLY when execution strictly succeeds (`VmState::HALT`)
    /// with 100% byte-identical storage mutations, notifications, and femtoGAS accounting
    /// to canonical VM execution; returns `Ok(None)` before mutating `snapshot` for any
    /// ineligible, faulting, contract-target, or policy-mutated transaction so the caller
    /// falls back cleanly to [`Self::open_application`].
    #[allow(clippy::too_many_arguments)]
    fn try_execute_direct_fast_op(
        &self,
        _tx: &neo_protocol::payloads::Transaction,
        _tx_hash: &UInt256,
        _container: &Arc<dyn Verifiable>,
        _snapshot: &Arc<PersistenceDataCache>,
        _block: &Arc<Block>,
        _cache: &NativeCacheHandle,
        _detailed: bool,
        _defer_publish: bool,
        _rw_set: Option<&mut RwSetTracker>,
    ) -> Result<Option<DirectFastOpOutcome>, LedgerError> {
        Ok(None)
    }

    /// Acquires a fresh or recycled child overlay over `parent` for step 10.
    fn acquire_child_overlay(
        &self,
        parent: &Arc<PersistenceDataCache>,
    ) -> Arc<PersistenceDataCache> {
        Arc::new(parent.clone_cache_from_arc())
    }

    /// Returns a clean child overlay to the factory's pool after step 10 finishes.
    fn recycle_child_overlay(&self, _overlay: Arc<PersistenceDataCache>) {}
}
