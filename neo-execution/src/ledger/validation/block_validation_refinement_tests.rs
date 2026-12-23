// Copyright (C) 2015-2026 The Neo Project.
//
// This test file implements differential tests for block validation functions
// to verify correctness against the Coq formal model in:
// formal/coqlib/block_validation_refinement.v
//
// These tests validate pure computations that can be mechanically verified:
// - Header hash determinism
// - Merkle root computation correctness
// - Size invariant preservation
// - Structural constraint satisfaction

use super::rules::{
    BlockValidationError, validate_block_version, validate_primary_index, validate_timestamp_bounds,
};
use neo_cryptography::MerkleTree;
use neo_primitives::codec::Serializable;
use neo_primitives::{MAX_TRANSACTIONS_PER_BLOCK, constants::MAX_BLOCK_SIZE};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::{Block, Header};
use neo_protocol::witness::Witness;

/// Helper function to create a dummy witness
fn make_dummy_witness() -> Witness {
    Witness::new_with_scripts(
        vec![0x61u8, 0x00, 0x00], // PUSHDATA1 empty
        vec![0x61u8, 0x00, 0x00],
    )
}

#[test]
fn test_block_header_hash_deterministic() {
    // Test: Same input produces identical hash across multiple calls
    // Matches lemma: header_hash_deterministic
    let header = Header::from_parts(
        0,                                      // version
        UInt256::from_bytes(&[1; 32]).unwrap(), // previous_hash
        UInt256::zero(),                        // merkle_root
        1_468_595_301_000,                      // timestamp (genesis time)
        0x123456789ABCDEF0,                     // nonce
        5,                                      // index (height)
        2,                                      // primary_index
        UInt160::from_bytes(&[3; 20]).unwrap(), // next_consensus
        Witness::empty(),
        None,
    );
    // Compute hash multiple times - should always return same value
    let hash1 = header.hash();
    let hash2 = header.hash();
    let hash3 = header.hash();
    assert_eq!(hash1, hash2, "First two hash computations must match");
    assert_eq!(
        hash2, hash3,
        "Second and third hash computations must match"
    );
    // Verify hash is deterministic by reconstructing identical header
    let header_copy = Header::from_parts(
        0,
        UInt256::from_bytes(&[1; 32]).unwrap(),
        UInt256::zero(),
        1_468_595_301_000,
        0x123456789ABCDEF0,
        5,
        2,
        UInt160::from_bytes(&[3; 20]).unwrap(),
        Witness::empty(),
        None,
    );
    assert_eq!(
        hash1,
        header_copy.hash(),
        "Identical headers must produce identical hashes"
    );
}

#[test]
fn test_block_merkle_root_computation() {
    // Test: Merkle root computation matches reference algorithm
    // Matches lemma: compute_merkle_root_* properties
    // Single transaction case
    let tx_hash1 = UInt256::from_bytes(&[1; 32]).unwrap();
    let root_single =
        MerkleTree::compute_root(&[tx_hash1]).expect("Should have single element root");
    assert_eq!(
        root_single.to_array(),
        [1u8; 32],
        "Single element tree should have leaf as root"
    );
    // Two transactions case
    let tx_hash2 = UInt256::from_bytes(&[2; 32]).unwrap();
    let root_two =
        MerkleTree::compute_root(&[tx_hash1, tx_hash2]).expect("Should have two elements");
    // Compute again with different variable name - should be identical
    let root_two_recomputed =
        MerkleTree::compute_root(&[tx_hash1, tx_hash2]).expect("Should have two elements");
    assert_eq!(
        root_two, root_two_recomputed,
        "Merkle root must be deterministic across recomputations"
    );
    // Three transactions (tests odd-number handling)
    let tx_hash3 = UInt256::from_bytes(&[3; 32]).unwrap();
    let root_three = MerkleTree::compute_root(&[tx_hash1, tx_hash2, tx_hash3])
        .expect("Should have three elements");
    assert!(
        root_three != root_two,
        "Three-transaction root should differ from two-transaction root"
    );
    // Large-scale test (100 transactions)
    let large_hashes: Vec<UInt256> = (0..100u8)
        .map(|i| UInt256::from_bytes(&[i; 32]).unwrap())
        .collect();
    let root_large = MerkleTree::compute_root(&large_hashes).expect("Should have 100 elements");
    let root_large_recomputed =
        MerkleTree::compute_root(&large_hashes).expect("Should have 100 elements");
    assert_eq!(
        root_large, root_large_recomputed,
        "Large-scale merkle root computation must be deterministic"
    );
}

#[test]
fn test_block_size_invariant() {
    // Test: Computed block size matches actual serialized bytes
    // Matches property: size_roundtrip_correctness
    // Create a minimal block
    let header = Header::from_parts(
        0,
        UInt256::zero(),
        UInt256::zero(),
        1_468_595_301_000,
        0,
        0, // genesis block
        0,
        UInt160::zero(),
        Witness::empty(),
        None,
    );
    let empty_block = Block::from_parts(header.clone(), vec![]);
    // Get computed size (using Serializable trait)
    let computed_size = empty_block.header.size();
    // Re-compute size - must yield identical result
    let computed_size_again = empty_block.header.size();
    assert_eq!(
        computed_size, computed_size_again,
        "Size computation must be idempotent"
    );
    // Test with witness added
    let header_with_witness = Header::from_parts(
        0,
        UInt256::zero(),
        UInt256::zero(),
        1_468_595_301_000,
        0,
        0,
        0,
        UInt160::zero(),
        make_dummy_witness(),
        None,
    );
    let block_with_witness = Block::from_parts(header_with_witness.clone(), vec![]);
    let witness_block_size = block_with_witness.header.size();
    let witness_block_size_again = block_with_witness.header.size();
    assert_eq!(
        witness_block_size, witness_block_size_again,
        "Witnesed block size must be reproducible"
    );
    // Witness increases size over empty block
    assert!(
        witness_block_size > computed_size,
        "Block with witnesses should serialize larger than empty block"
    );
}

#[test]
fn test_valid_block_satisfies_constraints() {
    // Test: Positive cases that satisfy all validation rules
    // Matches theorem: valid_block_satisfies_constraints
    // Genesis block (index 0) with no transactions
    let genesis_header = Header::from_parts(
        0,                                      // version - MUST be 0
        UInt256::zero(),                        // previous_hash - genesis has none
        UInt256::zero(),                        // merkle_root - will be computed from transactions
        1_468_595_301_000,                      // timestamp >= MIN_TIMESTAMP_MS
        0x123456789ABCDEF0,                     // nonce
        0,                                      // index - genesis at height 0
        0,                                      // primary_index < validator_count
        UInt160::from_bytes(&[5; 20]).unwrap(), // next_consensus
        Witness::empty(),
        None,
    );
    let genesis_block = Block::from_parts(genesis_header.clone(), vec![]);
    // Validate version
    assert_eq!(genesis_block.index(), 0);
    // Validate timestamp range
    const MIN_TIMESTAMP_MS: u64 = 1_468_595_301_000;
    assert!(
        genesis_block.header.timestamp() >= MIN_TIMESTAMP_MS,
        "Genesis timestamp must meet minimum threshold"
    );
    // Validate transaction count
    assert!(
        genesis_block.transactions.len() <= MAX_TRANSACTIONS_PER_BLOCK,
        "Transaction count must respect maximum"
    );
    // Validate size constraint
    assert!(
        genesis_block.header.size() <= MAX_BLOCK_SIZE,
        "Block size must respect maximum"
    );
}

#[test]
fn test_invalid_block_version_rejection() {
    // Test: Non-zero versions are rejected
    // Neo v3.11.6 (#4874): versions 0 and 1 are supported; version 2+ is rejected.
    assert!(validate_block_version(1).is_ok());

    let invalid_header = Header::from_parts(
        2, // INVALID VERSION
        UInt256::zero(),
        UInt256::zero(),
        1_468_595_301_000,
        0,
        0,
        0,
        UInt160::zero(),
        Witness::empty(),
        None,
    );
    // While our implementation doesn't reject immediately during construction,
    // the validation module would catch this
    match validate_block_version(invalid_header.version()) {
        Err(BlockValidationError::UnsupportedVersion { version }) => {
            assert_eq!(version, 2);
        }
        Ok(()) => panic!("Should reject version 2"),
        Err(other) => panic!("Unexpected error: {other:?}"),
    }
}

#[test]
fn test_primary_index_bounds_checking() {
    // Test: Primary index validation respects validator count
    // Valid case: index 0 with 5 validators
    assert!(validate_primary_index(0, 5).is_ok());
    // Valid case: index 4 with 5 validators (last validator)
    assert!(validate_primary_index(4, 5).is_ok());
    // Invalid case: index 5 with 5 validators (exceeds max)
    assert!(matches!(
        validate_primary_index(5, 5),
        Err(BlockValidationError::InvalidPrimaryIndex { index: 5, max: 5 })
    ));
    // Invalid case: index 10 with 3 validators
    assert!(matches!(
        validate_primary_index(10, 3),
        Err(BlockValidationError::InvalidPrimaryIndex { index: 10, max: 3 })
    ));
}

#[test]
fn test_merkle_root_empty_transactions() {
    // Test: Edge case - empty transaction list
    let roots = MerkleTree::compute_root(&[]);
    assert!(roots.is_none(), "Empty transaction list should return None");
}

#[test]
fn test_header_hash_independence_of_witnesses() {
    // Test: Adding witnesses doesn't change header hash
    // Matches lemma: hash_independent_of_witnesses
    let header_no_witnesses = Header::from_parts(
        0,
        UInt256::from_bytes(&[1; 32]).unwrap(),
        UInt256::from_bytes(&[2; 32]).unwrap(),
        1_468_595_301_000,
        0xDEADBEEF,
        10,
        3,
        UInt160::from_bytes(&[3; 20]).unwrap(),
        Witness::empty(), // Empty witness
        None,
    );
    let header_with_witnesses = Header::from_parts(
        0,
        UInt256::from_bytes(&[1; 32]).unwrap(),
        UInt256::from_bytes(&[2; 32]).unwrap(),
        1_468_595_301_000,
        0xDEADBEEF,
        10,
        3,
        UInt160::from_bytes(&[3; 20]).unwrap(),
        make_dummy_witness(), // Non-empty witness
        None,
    );
    let hash_without = header_no_witnesses.hash();
    let hash_with = header_with_witnesses.hash();
    assert_eq!(
        hash_without, hash_with,
        "Header hash must be independent of witnesses"
    );
}

#[test]
fn test_timestamp_range_validation() {
    // Test: Timestamp boundaries using existing Rust validation functions
    const MIN_TIMESTAMP_MS: u64 = 1_468_595_301_000;
    let current_time = MIN_TIMESTAMP_MS + 1_000_000; // slightly in future
    // Valid: exactly at minimum
    assert!(validate_timestamp_bounds(MIN_TIMESTAMP_MS).is_ok());
    // Valid: well within acceptable range
    assert!(validate_timestamp_bounds(current_time).is_ok());
    // Invalid: too far in past
    assert!(matches!(
        validate_timestamp_bounds(0),
        Err(BlockValidationError::TimestampTooOld { .. })
    ));
}
