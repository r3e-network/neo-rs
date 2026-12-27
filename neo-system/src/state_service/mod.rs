//! State-root computation, persistence, and verification service.
//!
//! Phase 1 S3: extracted from `neo-system::state_service` (TypeId identity
//! preserved: `neo_system::state_service` re-exports this crate). The commit
//! pipeline — [`commit_handlers`] — computes MPT state roots during block
//! persistence through the [`StateCommitContext`] port; the runtime glue that
//! adapts `NeoSystemContext` to the port and implements the shared blockchain
//! handler traits lives in neo-system (`state_service_glue`).
//!
//! The optional `state-verifier` feature adds [`state_verification`]: signed
//! state-root verification against the unified signing service.

pub mod async_pipeline;
pub mod commit_handlers;
pub mod context;
// Canonical key/value schema for out-of-process read-only auditors.
pub mod record_schema;
// State proofs (`getproof` / `verifyproof` / `getstate`) over the canonical trie.
pub mod proofs;
pub mod services;
/// `Extension0` (`0xF0`) State-Sync Sidecar wire framing codec for Snap Sync.
pub mod sidecar;
/// Staged Sync bottom-up MPT rebuild and StateRoot-anchored Snap Sync range proofs.
pub mod snap_sync;
/// Canonical zero-trust state-snapshot manifest and chunk importer (NeoFS / HTTP mirrors).
pub mod snapshot_manifest;
mod state_root;
/// Pure-memory stateless execution witness verification (`zkNeo` foundation).
pub mod stateless_witness;
mod store;
/// Bounded in-memory undo ring buffer for recent pruned-mode state proofs.
pub mod undo_ring;

use std::sync::Arc;

use neo_primitives::UInt256;

#[cfg(feature = "state-verifier")]
pub mod state_verification;

/// Test helpers for building native-contract storage fixtures.
///
/// Phase 1 S3: always compiled and public so cross-crate consumers
/// (`neo-system::blockchain::tests`, state-verification tests) can build the
/// same role-designation records.
pub mod test_support;

// Re-export state root types
pub use async_pipeline::{
    AsyncBlockWork, AsyncStateRootConfig, AsyncStateRootPipeline, AsyncStateRootStats,
    DEFAULT_ASYNC_MAX_QUEUED_BYTES, PREFIX_PENDING_CHANGESET,
};
pub use commit_handlers::{
    StagedStateRootBatchCommit, StateRootBatchSession, StateRootCommitProfile,
    StateRootNodeCacheStats, StateRootProfileSink, StateServiceCommitHandlers,
};
pub use context::StateCommitContext;
pub use neo_storage::persistence::providers::static_file::{
    FlatHistoryRecord, FlatHistoryStore, StaticFileConfig,
};
pub use proofs::{
    DEFAULT_MAX_HISTORY_REPLAY_BLOCKS, FlatHistoryFallback, StateProofError,
    find_states_with_history, find_states_with_undo, get_proof_with_history, get_proof_with_undo,
    get_state_and_proof_with_history, get_state_with_history, get_state_with_undo,
};
pub use services::StateStoreService;
pub use snap_sync::{
    MAX_RANGE_PROOF_ENTRIES, MAX_RANGE_PROOF_NODES, StateRangeProof, build_state_range_proof,
    next_storage_key, rebuild_mpt_from_plain_state, verify_and_apply_snap_range,
    verify_state_range_proof,
};
pub use state_root::{STATE_SERVICE_CATEGORY, StateRoot};
pub use store::{StateRootStore, read_validated_root_cursor};
pub use undo_ring::{
    DEFAULT_PRUNED_UNDO_DEPTH, DEFAULT_PRUNED_UNDO_MAX_BYTES, OverlayMptSnapshot, StateUndoRing,
};

// State verification surface (feature-gated, mirrors the historical
// neo-system::state_verification module).
#[cfg(feature = "state-verifier")]
pub use state_verification::{
    StateRootSource, StateServiceVerification, StateVerificationError, StoreStateRootSource,
    verify_merkle_proof, verify_state_root,
};

#[cfg(feature = "state-verifier")]
impl crate::events::handlers::WalletChangedHandler for StateServiceVerification {
    fn wallet_provider_wallet_changed_handler(&self, wallet: Option<Arc<dyn neo_wallets::Wallet>>) {
        self.on_wallet_changed(wallet);
    }
}

/// Event emitted when a validated state root is persisted.
#[derive(Debug, Clone)]
pub struct ValidatedRootPersisted {
    /// Block index of the persisted validated state root.
    pub index: u32,
}

/// ExEx-style post-persist observation of a committed block.
///
/// Carries everything the committed block changed about the state — the block,
/// the new MPT root, and the contract storage changeset — so subscribers can
/// react without re-reading the store. Publication is best-effort: it never
/// blocks persistence and never affects the canonical result.
///
/// # Durability
///
/// The event is published once the block is canonical in this process, right
/// after the commit pipeline's store step returned. That is a durability barrier
/// for a regular one-block commit, but not for the coalesced empty-block import,
/// which writes one physical transaction for a whole batch: its events arrive
/// before that transaction is committed. A consumer that must never run ahead of
/// storage therefore re-derives its position from `index` against the store
/// after a restart.
#[derive(Clone, Debug)]
pub struct PostPersistCommit {
    /// Height of the committed block.
    pub index: u32,
    /// Hash of the committed block.
    pub block_hash: UInt256,
    /// State root after the block's changes.
    pub state_root: UInt256,
    /// The committed block.
    pub block: Arc<neo_protocol::payloads::Block>,
    /// Contract storage changes the block applied, in trie key order.
    /// `None` marks a deletion.
    pub changeset: Arc<Vec<(Vec<u8>, Option<Vec<u8>>)>>,
}

/// State service settings for state root computation and verification.
///
/// Configures the state root tracking service that:
/// - Computes and validates MPT state roots
/// - Verifies state root signatures from committee nodes
/// - Provides state proof generation and verification
///
/// # Implementation Reference
///
/// Mirrors C# Neo `StateService` plugin configuration:
/// - `Neo.Plugins.StateService.Settings`
/// - Used by `Neo.Plugins.StateService.StatePlugin`
#[derive(Debug, Clone)]
pub struct StateServiceSettings {
    /// Whether to maintain full state trie (vs. pruned state).
    pub full_state: bool,

    /// Database path for state store (supports {0} for network substitution).
    pub path: String,

    /// Network magic value for validation.
    pub network: u32,

    /// Enable automatic state root verification when wallet changes.
    pub auto_verify: bool,

    /// Maximum items returned by state service queries.
    pub max_find_result_items: usize,

    /// Policy for handling unhandled exceptions.
    pub exception_policy: UnhandledExceptionPolicy,
}

/// Policy for handling unhandled exceptions in plugins.
///
/// Owned by `neo-primitives` so every plugin-style service shares one policy
/// vocabulary; it is re-exported here for this crate's settings surface.
pub use neo_primitives::UnhandledExceptionPolicy;
