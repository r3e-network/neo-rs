//! Ledger persistence and block/transaction validation subsystem.

pub mod block_cache_budget;
pub mod blockchain;
pub mod events;
pub mod hydration;
pub mod ledger_context;
pub mod persistence;
pub mod services;
/// Block, header, transaction, and witness validation.
pub mod validation;

// Re-export key types at the crate root
pub use block_cache_budget::{
    BLOCK_CACHE_ENTRY_OVERHEAD, BlockCacheBudget, BlockCacheReservation,
    DEFAULT_BLOCK_CACHE_BUDGET_BYTES, block_cache_cost, execution_block_cache_cost,
    payload_block_cache_cost,
};
pub use ledger_context::{DEFAULT_BLOCK_CACHE_CAPACITY, LedgerContext};
pub use services::LedgerService;
pub use validation::{HeaderCache, HeaderCacheIter};

// Re-export the ledger-owned hydration surface
pub use hydration::{
    LedgerHydrationError, LedgerHydrationResult, PREFIX_TRACEABLE_LEDGER_FLOOR, PointerField,
    hydrate_ledger, hydrate_ledger_tip_for_checkpoint_replay, hydrate_ledger_trailing_window,
    read_traceable_ledger_floor,
};

// Re-export blockchain types
pub use blockchain::admission::{
    BlockAdmissionPort, PersistenceAdmission, admit_block_for_persistence,
    admit_contiguous_cached_block,
};
pub use blockchain::cache_policy::{
    BlockCachePolicy, EvictedBlock, MAX_BLOCK_CACHE_SIZE, MAX_UNVERIFIED_CACHE_BYTES,
    MAX_UNVERIFIED_CACHE_SIZE, MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT, PersistedBodyCache,
    RetainedBlock,
};
pub use blockchain::types::{
    BlockchainCommand, BlockchainHandle, FillCompleted, FillMemoryPool, HeadersDone, Import,
    ImportDisposition, InventoryPayload, PersistCompleted, PersistFailed, PreverifyCompleted,
    RelayOutcome, RelayReply, RelayResult, Reverify, ReverifyItem, UnverifiedBlocksList,
    classify_import_block,
};

// Re-export persistence types
pub use persistence::{
    ApplicationEnginePort, CommitContext, CommitParticipant, EngineFactory, EvidenceSink,
    ExecutionReceipt, FaultCategory, FaultObservation, LedgerError, LedgerResult,
    MAX_PENDING_FAULT_OBSERVATIONS_PER_BLOCK, NativeCacheHandle, NativeEnginePort, PersistOptions,
    PersistReceipt, PersistenceProfiler, PersistenceStage, RuntimeCacheSink, SeededNativeContracts,
    SnapshotStore, SpeculativeExecution, StageContext, StoreTransactionPort,
    TransactionLoopContext, TransactionLoopOutcome, TransactionLoopStrategy, execute_serially,
    persist_block, persist_block_profiled, persist_block_with_loop_strategy,
    persist_block_with_loop_strategy_arc,
};

// Re-export validation types
pub use validation::{
    BlockLike, BlockValidationError, ClassifiedWitnesses, DEFAULT_MEMPOOL_WITNESS_TIMEOUT,
    HEADER_VERIFY_GAS, LedgerWitnessHashResolver, MAX_HEADERS, MAX_TIMESTAMP_DRIFT_MS,
    MIN_TIMESTAMP_MS, SnapshotValidationCache, StandardWitnessVerification,
    TransactionVerificationContext, VerifiableExt, attribute_network_fee,
    block_script_hashes_for_verifying, calculate_block_network_fee,
    header_script_hashes_for_verifying, header_witness_fee_params, oracle_fixed_script,
    parse_single_signature_contract, parse_single_signature_invocation,
    transaction_script_hashes_for_verifying, transaction_sign_data, validate_block_size,
    validate_block_size_raw, validate_block_version, validate_merkle_root,
    validate_no_duplicate_transactions, validate_primary_index, validate_timestamp_bounds,
    validate_timestamp_progression, validate_transaction_count, validate_transaction_count_raw,
    validate_wire_transaction_count_raw, validate_witness_scripts, verify_attribute, verify_block,
    verify_block_integrity, verify_block_proposal_policy, verify_block_transactions,
    verify_block_with_cache, verify_execution_block_integrity, verify_header, verify_header_after,
    verify_header_after_stateless, verify_header_after_with_cache, verify_header_after_with_fee,
    verify_header_after_with_fee_and_cache, verify_header_batch_parallel, verify_header_with_cache,
    verify_header_witness_against_hash, verify_header_witness_v1, verify_standard_witness,
    verify_transaction, verify_transaction_state_dependent,
    verify_transaction_state_dependent_at_height,
    verify_transaction_state_dependent_classified_refs_with_gate,
    verify_transaction_state_dependent_preverified,
    verify_transaction_state_dependent_preverified_refs,
    verify_transaction_state_dependent_preverified_refs_with_deadline,
    verify_transaction_state_dependent_preverified_refs_with_gate,
    verify_transaction_state_dependent_refs, verify_transaction_state_independent,
    verify_transaction_state_independent_classified,
    verify_transaction_state_independent_classified_inline, verify_transaction_witness,
    verify_transaction_witness_with_deadline, verify_witness, verify_witness_multi_signature,
    verify_witness_signature, verify_witnesses,
};

// Re-export commonly used types from dependencies
pub use neo_primitives::VerifyResult;
pub use neo_protocol::block::Block;

// Re-export genesis block creation from neo-native-contracts
pub use crate::create_genesis_block;

pub mod application_executed;
pub use application_executed::ApplicationExecuted;
