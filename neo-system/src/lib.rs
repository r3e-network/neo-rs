#![forbid(unsafe_code)]
//! Node system orchestration: the canonical `NeoSystem` runtime, core actors
//! (blockchain, local node, task manager, transaction router), the P2P actor
//! layer, the event/handler system, the oracle service and the state-service
//! commit pipeline.
//!
//! # Module layout (task W3-C2)
//!
//! - [`neo_system`]: `NeoSystem` / `NeoSystemContext` orchestration runtime
//! - [`blockchain`]: the blockchain actor (block import/persist/relay)
//! - [`network::p2p`]: `LocalNode`, `RemoteNode`, `TaskManager`, `TaskSession`
//!   actors; the wire vocabulary they orchestrate is re-exported from
//!   `neo-core::network::p2p` so historical paths keep resolving
//! - [`events`]: `EventManager` plus the `i_event_handlers` traits
//! - [`oracle_service`]: oracle service shell over the `neo-oracle` engine
//! - [`state_service`]: state-root commit handlers wired into block persistence
//! - [`services`]: the authoritative `SystemContext` trait
//! - [`adapters`]: dispatch adapters bridging canonical service ports
//!
//! Concurrency runs directly over typed Tokio channels and broadcast buses.

pub mod adapters;
pub mod blockchain;
pub mod events;
/// Sandboxed fuel-metered WebAssembly ExEx plugin host (feature `exex-wasm`).
#[cfg(feature = "exex-wasm")]
pub mod exex_wasm;
// Phase 1 S2: the mempool lives in the dedicated `neo-mempool` crate.
// The re-export freezes every historical `crate::mempool::*` / `neo_system::mempool::*`
// path (TypeId identity preserved: single definition, re-exported).
pub use neo_consensus::mempool;
// Phase 1 S1: the P2P actor layer lives in the dedicated `neo-p2p` crate.
// The re-export freezes every historical `crate::network::*` / `neo_system::network::*`
// path (TypeId identity preserved: single definition, re-exported).
pub use neo_p2p as network;
pub mod oracle_service;
pub mod services;
// Phase 1 S3: the state-root service lives in the dedicated `neo-state-service`
// crate. The re-export freezes every historical `crate::state_service::*` /
// `neo_system::state_service::*` path (TypeId identity preserved: single
// definition, re-exported).
pub mod state_service;
// Runtime glue: handler-trait impls + NeoSystemContext adapter for the
// extracted state-service types (trait vocabulary stays in neo-system).
mod state_service_glue;

pub mod neo_system;

/// Event handler interfaces (consolidated in [`events::handlers`]).
///
/// Matches C# `Neo.IEventHandlers`. Kept at the historical module path from
/// `neo-core` so moved code and consumers keep resolving.
pub mod i_event_handlers {
    pub use crate::events::handlers::{CommittedHandler, CommittingHandler, WalletChangedHandler};
}

// Task 208: state root verification service moved from
// neo-core::state_service::verification; gated behind `state-verifier` so only
// consumers that register the verifier (e.g. neo-node) pay for it.
// Phase 1 S3: the module lives in neo-state-service; re-export freezes the
// historical `neo_system::state_verification::*` paths.
#[cfg(feature = "state-verifier")]
pub use state_service::state_verification;

pub use events::{EventHandler, EventManager, PluginEvent, broadcast_plugin_event};
pub use services::SystemContext;

pub use neo_system::persistence::stateless;
pub use neo_system::persistence::stateless::{
    BlockExecutionWitness, StatelessBlockOutput, StatelessError, execute_block_stateless,
};
pub use neo_system::{
    BlockStmTransactionLoop, DagPartition, EmptyBlockProfileSnapshot, ExecutionMode,
    ExecutionProfileSnapshot, ExecutionStats, FastPathStatsSnapshot, MvMemory, NeoSystem,
    NeoSystemBuilder, NeoSystemContext, PERSISTENCE_STAGE_NESTING, ParallelExecutionSnapshot,
    ReadinessSource, ReadinessStatus, STATE_STORE_SERVICE, ServiceRegistry,
    TRANSACTION_EXECUTION_OBSERVATION_RULE_VERSION,
    TRANSACTION_EXECUTION_OBSERVATION_SCHEMA_VERSION, TransactionExecutionExceptionCategory,
    TransactionExecutionObservation, TransactionExecutionSink, TransactionExecutionStage,
    TransactionRouterHandle, TxFootprint, block_stm_execute_block,
};

// Re-export MemoryPool from the extracted neo-mempool crate
pub use mempool::MemoryPool;

// State verification handler for wallet-based state root verification
#[cfg(feature = "state-verifier")]
pub use state_verification::StateServiceVerification;
