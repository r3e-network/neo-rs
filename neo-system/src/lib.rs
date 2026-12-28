#![forbid(unsafe_code)]
//! Node system orchestration: the canonical `NeoSystem` runtime, core tasks
//! (blockchain, local node, task manager, transaction router), the event/handler
//! system, and the state-service commit pipeline.
//!
//! # Module layout
//!
//! - [`neo_system`]: `NeoSystem` / `NeoSystemContext` orchestration runtime
//! - [`blockchain`]: the blockchain loop (block import/persist/relay)
//! - [`events`]: strongly typed blockchain commit and wallet event handler traits
//! - [`mempool`]: transaction memory pool, quarantine, and preverification router
//! - [`state_service`]: state-root commit handlers wired into block persistence
//! - [`services`]: the authoritative `SystemContext` trait
//!
//! Concurrency runs directly over typed Tokio channels and broadcast buses.

pub mod blockchain;
pub mod events;
/// Sandboxed fuel-metered WebAssembly ExEx plugin host (feature `exex-wasm`).
#[cfg(feature = "exex-wasm")]
pub mod exex_wasm;
/// Transaction memory pool, quarantine, and preverification router.
pub mod mempool;
/// Embeddable Node-as-a-Library SDK (`NeoNodeBuilder`).
pub mod sdk;
pub mod services;
pub mod snapshot_history;
pub mod state_reads;
pub mod state_service;

pub mod neo_system;

#[cfg(feature = "state-verifier")]
pub use state_service::state_verification;

pub use services::SystemContext;
pub use state_reads::{BlockStateReadsEntry, StateReadsConfig, StateReadsService};

pub use neo_system::persistence::stateless;
pub use neo_system::persistence::stateless::{
    BlockExecutionWitness, StatelessBlockOutput, StatelessError, execute_block_stateless,
};
pub use neo_system::{
    BlockStmTransactionLoop, BlockVmActivity, DagPartition, EmptyBlockProfileSnapshot,
    ExecutionMode, ExecutionProfileSnapshot, ExecutionStats, FastPathStatsSnapshot, MvMemory,
    NcspBatchItem, NeoSystem, NeoSystemBuilder, NeoSystemContext, NonStateHandlersSuspendGuard,
    PERSISTENCE_STAGE_NESTING, ParallelExecutionSnapshot, ReadinessStatus,
    TRANSACTION_EXECUTION_OBSERVATION_RULE_VERSION,
    TRANSACTION_EXECUTION_OBSERVATION_SCHEMA_VERSION, TransactionExecutionExceptionCategory,
    TransactionExecutionObservation, TransactionExecutionSink, TransactionExecutionStage,
    TransactionRouterHandle, TxFootprint, VerificationOverlay, block_stm_execute_block,
};

pub use mempool::MemoryPool;

// State verification handler for wallet-based state root verification
#[cfg(feature = "state-verifier")]
pub use state_verification::StateServiceVerification;
