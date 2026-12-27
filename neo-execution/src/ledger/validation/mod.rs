/// Transaction attribute validation and fee calculation.
pub mod attribute;
/// Full block validation and network fee calculation.
pub mod block;
/// Block header validation and witness checks.
pub mod header;
/// Bounded FIFO cache for recently verified block headers.
pub mod header_cache;
/// Witness script-hash resolution for verifiable containers.
pub mod resolver;
/// Structural and consensus block validation rules.
pub mod rules;
/// State-independent and state-dependent transaction validation.
pub mod transaction;
/// Per-sender fee and oracle-response tracking during transaction verification.
pub mod transaction_context;
/// Standard signature/multi-signature quick checks and VM witness verification.
pub mod transaction_witness;
/// Worker admission for local transaction checks and disposable trials.
pub mod transaction_workers;
/// Generic VM witness verification for headers, blocks, and transactions.
pub mod witness;
/// Low-level cryptographic signature verification helpers for witnesses.
pub mod witness_crypto;

pub use attribute::{
    attribute_network_fee, oracle_fixed_script, verify_attribute, verify_attribute_at_height,
};
pub use block::{
    calculate_block_network_fee, verify_block, verify_block_integrity,
    verify_block_proposal_policy, verify_block_transactions, verify_block_with_cache,
    verify_execution_block_integrity,
};
pub use header::{
    HEADER_VERIFY_GAS, header_witness_fee_params, validate_header_against_previous, verify_header,
    verify_header_after, verify_header_after_stateless, verify_header_after_with_cache,
    verify_header_after_with_fee, verify_header_after_with_fee_and_cache,
    verify_header_batch_parallel, verify_header_with_cache, verify_header_witness_against_hash,
    verify_header_witness_v1,
};
pub use header_cache::{HeaderCache, HeaderCacheIter, MAX_HEADERS};
pub use resolver::{
    LedgerWitnessHashResolver, VerifiableExt, block_script_hashes_for_verifying,
    header_script_hashes_for_verifying, transaction_script_hashes_for_verifying,
};
pub use rules::{
    BlockLike, BlockValidationError, MAX_TIMESTAMP_DRIFT_MS, MIN_TIMESTAMP_MS, validate_block_size,
    validate_block_size_raw, validate_block_version, validate_merkle_root,
    validate_no_duplicate_transactions, validate_primary_index, validate_timestamp_bounds,
    validate_timestamp_progression, validate_transaction_count, validate_transaction_count_raw,
    validate_wire_transaction_count_raw, validate_witness_scripts,
};
pub use transaction::{
    ClassifiedWitnesses, SnapshotValidationCache, transaction_sign_data, verify_transaction,
    verify_transaction_state_dependent, verify_transaction_state_dependent_at_height,
    verify_transaction_state_dependent_classified_refs_with_gate,
    verify_transaction_state_dependent_preverified,
    verify_transaction_state_dependent_preverified_refs,
    verify_transaction_state_dependent_preverified_refs_with_deadline,
    verify_transaction_state_dependent_preverified_refs_with_gate,
    verify_transaction_state_dependent_refs, verify_transaction_state_independent,
    verify_transaction_state_independent_classified,
    verify_transaction_state_independent_classified_inline,
};
pub use transaction_context::TransactionVerificationContext;
pub use transaction_witness::{
    DEFAULT_MEMPOOL_WITNESS_TIMEOUT, StandardWitnessVerification, classify_standard_witness,
    parse_single_signature_contract, parse_single_signature_invocation, verify_standard_witness,
    verify_transaction_witness, verify_transaction_witness_with_deadline,
};
pub use witness::{verify_witness, verify_witnesses};
pub use witness_crypto::{verify_witness_multi_signature, verify_witness_signature};

#[cfg(test)]
mod block_validation_compliance_tests;
#[cfg(test)]
mod block_validation_refinement_tests;
#[cfg(test)]
mod header_tests;
#[cfg(test)]
mod multisig_validation_refinement_tests;
#[cfg(test)]
mod transaction_context_tests;
#[cfg(test)]
mod witness_tests;
#[cfg(test)]
mod witness_validation_refinement_tests;
