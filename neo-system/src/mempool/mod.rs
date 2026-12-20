//! Memory pool for Neo blockchain transaction management.
//!
//! This module provides the canonical mempool implementation, preserving all
//! historical behaviors: capacity, priority, fee, conflicts, oracle duplicate,
//! removal reasons, events, clash, snapshot admission, and quarantine lifecycle.
//!
//! # Dependency alignment
//!
//! - Consumes `neo_execution::ledger::validation::TransactionVerificationContext` as the
//!   authoritative fee/oracle tracking context.
//! - Consumes `neo_primitives::{VerifyResult, TransactionRemovalReason}` as
//!   single-source-of-truth protocol enums.

pub mod admission;
/// Rolling per-sender micro-fee-escalation and replacement-churn detector.
pub mod fee_escalation;
pub mod memory_pool;
pub mod new_transaction_event_args;
/// Pool entry metadata and ordering comparator.
pub mod pool_item;
pub mod services;
pub mod transaction_removed_event_args;
pub mod transaction_router;
/// Pre-consensus multi-dimensional anomalous transaction firewall.
pub mod tx_firewall;
/// Epoch-scoped verified witness ticket cache for zero-repeat validation.
pub mod witness_ticket;

// Re-export primary types at crate root for ergonomic consumption.
pub use admission::{
    AdmissionChainPort, ChainQuery, ChainQueryError, ChainQueryResult,
    admit_preverified_transaction, admit_preverified_transaction_unobserved, admit_transaction,
    admit_transaction_unobserved,
};
pub use fee_escalation::{
    FEE_ESCALATION_WINDOW_MS, FeeEscalationDetector, MICRO_BUMP_STRIKE_THRESHOLD,
    MICRO_CONFLICT_REPLACEMENT_THRESHOLD,
};
pub use memory_pool::DEFAULT_MAX_TRANSACTIONS_PER_SENDER;
pub use memory_pool::MemoryPool;
#[cfg(feature = "quarantine")]
pub use memory_pool::{
    QuarantineConfig, QuarantineError, QuarantineExpiryReview, QuarantineMetadata,
};
pub use new_transaction_event_args::NewTransactionEventArgs;
pub use pool_item::PoolItem;
pub use services::MempoolService;
pub use transaction_removed_event_args::TransactionRemovedEventArgs;
pub use transaction_router::TransactionRouter;
pub use tx_firewall::{
    BlacklistDimension, BlacklistEntry, BlacklistMatch, DEFAULT_AUTO_STRIKE_TTL_MS,
    MAX_BLACKLIST_ENTRIES_PER_DIM, MAX_BLACKLIST_TTL_MS, MIN_BLACKLIST_TTL_MS, STRIKE_WINDOW_MS,
    TxAnomalyFirewall, extract_called_contracts, script_sha256,
};
pub use witness_ticket::{
    DEFAULT_WITNESS_TICKET_CAPACITY, VerifiedWitnessTicket, WitnessTicketCache,
};

// Re-export the preverify-completed event from its authoritative location: the
// router produces it, the blockchain actor consumes it, one definition.
pub use neo_execution::ledger::PreverifyCompleted;
