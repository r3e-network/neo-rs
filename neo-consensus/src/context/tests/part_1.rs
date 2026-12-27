#![allow(dead_code, unused_imports)]

use super::super::*;
use super::*;
use crate::test_support::create_test_validators;

#[test]
fn quorum_helpers_follow_the_dbft_threshold() {
    // C# `ConsensusContext`: f = (n - 1) / 3, M = n - f.
    assert_eq!((fault_tolerance(0), required_signatures(0)), (0, 0));
    assert_eq!((fault_tolerance(1), required_signatures(1)), (0, 1));
    assert_eq!((fault_tolerance(4), required_signatures(4)), (1, 3));
    assert_eq!((fault_tolerance(7), required_signatures(7)), (2, 5));
    assert_eq!((fault_tolerance(10), required_signatures(10)), (3, 7));
    assert_eq!((fault_tolerance(21), required_signatures(21)), (6, 15));

    let ctx = ConsensusContext::new(100, create_test_validators(7), Some(0), None);
    assert_eq!(ctx.f(), fault_tolerance(7));
    assert_eq!(ctx.m(), required_signatures(7));
}

#[test]
fn test_consensus_context_new() {
    let validators = create_test_validators(7);
    let ctx = ConsensusContext::new(100, validators, Some(0), None);

    assert_eq!(ctx.block_index, 100);
    assert_eq!(ctx.view_number, 0);
    assert_eq!(ctx.validator_count(), 7);
    assert_eq!(ctx.my_index, Some(0));
}

#[test]
fn test_f_and_m_calculations() {
    // 7 validators: f = 2, M = 5
    let validators = create_test_validators(7);
    let ctx = ConsensusContext::new(0, validators, None, None);
    assert_eq!(ctx.f(), 2);
    assert_eq!(ctx.m(), 5);

    // 4 validators: f = 1, M = 3
    let validators = create_test_validators(4);
    let ctx = ConsensusContext::new(0, validators, None, None);
    assert_eq!(ctx.f(), 1);
    assert_eq!(ctx.m(), 3);

    // 21 validators: f = 6, M = 15
    let validators = create_test_validators(21);
    let ctx = ConsensusContext::new(0, validators, None, None);
    assert_eq!(ctx.f(), 6);
    assert_eq!(ctx.m(), 15);
}

#[test]
fn test_primary_index() {
    let validators = create_test_validators(7);
    let mut ctx = ConsensusContext::new(0, validators, Some(0), None);

    // Block 0, view 0: primary = 0
    assert_eq!(ctx.primary_index(), 0);
    assert!(ctx.is_primary());

    // Block 0, view 1: primary = (0 - 1) mod 7 = 6 (matches C# DBFTPlugin)
    ctx.view_number = 1;
    assert_eq!(ctx.primary_index(), 6);
    assert!(!ctx.is_primary());

    // Block 7, view 0: primary = 0 (7 % 7 = 0)
    ctx.block_index = 7;
    ctx.view_number = 0;
    assert_eq!(ctx.primary_index(), 0);
}

#[test]
fn empty_roster_still_requires_a_preparation_hash() {
    let ctx = ConsensusContext::new(1, Vec::new(), None, None);
    assert_eq!(ctx.m(), 0);
    assert_eq!(ctx.count_preparations(), 0);
    assert!(!ctx.has_enough_prepare_responses());
    // The other two predicates only compare their counts with M.
    assert_eq!(ctx.count_commits_for_current_view(), 0);
    assert!(ctx.has_enough_commits());
    assert_eq!(ctx.count_change_views(1), 0);
    assert!(ctx.has_enough_change_views(1));
}

#[test]
fn test_has_enough_responses() {
    let validators = create_test_validators(7);
    let mut ctx = ConsensusContext::new(0, validators, Some(0), None);
    let preparation_hash = UInt256::from_bytes(&[0x11; 32]).expect("hash");
    ctx.preparation_hash = Some(preparation_hash);
    assert!(!ctx.has_enough_prepare_responses());

    ctx.prepare_request_received = true;
    for idx in 1u8..=3 {
        ctx.prepare_responses.insert(idx, vec![idx]);
        ctx.prepare_response_hashes.insert(idx, preparation_hash);
    }
    assert_eq!(ctx.count_preparations(), 4);
    assert!(!ctx.has_enough_prepare_responses()); // 4 < 5

    ctx.prepare_responses.insert(4, vec![4]);
    ctx.prepare_response_hashes.insert(4, preparation_hash);
    assert_eq!(ctx.count_preparations(), 5);
    assert!(ctx.has_enough_prepare_responses()); // 5 >= 5
}

#[test]
fn mismatched_prepare_response_hashes_do_not_count_toward_quorum() {
    let validators = create_test_validators(7);
    let mut ctx = ConsensusContext::new(0, validators, Some(1), None);
    let expected = UInt256::from_bytes(&[0x11; 32]).expect("hash");
    let other = UInt256::from_bytes(&[0x22; 32]).expect("hash");
    for idx in 1u8..=4 {
        ctx.prepare_responses.insert(idx, vec![idx]);
        ctx.prepare_response_hashes.insert(idx, other);
    }
    // Responses can precede the proposal they refer to.
    assert_eq!(ctx.count_preparations(), 0);
    assert!(!ctx.has_enough_prepare_responses());

    ctx.preparation_hash = Some(expected);
    ctx.prepare_request_received = true; // primary (0) implicit vote
    // 1 (PrepareRequest) + 0 matching responses < M=5
    assert_eq!(ctx.count_preparations(), 1);
    assert!(!ctx.has_enough_prepare_responses());

    ctx.prepare_response_hashes.insert(1, expected);
    ctx.prepare_response_hashes.insert(2, expected);
    ctx.prepare_response_hashes.insert(3, expected);
    ctx.prepare_response_hashes.insert(4, expected);
    assert!(ctx.has_enough_prepare_responses()); // 1 + 4 = 5
}

#[test]
fn primary_mismatched_response_without_prepare_request_does_not_count() {
    // Recovery / gossip path: preparation_hash known from peers, but this node
    // never verified PrepareRequest. Primary slot must not be filled by a
    // PrepareResponse bound to a different hash.
    let validators = create_test_validators(7);
    let mut ctx = ConsensusContext::new(0, validators, Some(1), None);
    let expected = UInt256::from_bytes(&[0x11; 32]).expect("hash");
    let other = UInt256::from_bytes(&[0x22; 32]).expect("hash");
    ctx.preparation_hash = Some(expected);
    ctx.prepare_request_received = false;

    // Primary (0) sends divergent PrepareResponse; backups 1..=4 match expected.
    ctx.prepare_responses.insert(0, vec![0]);
    ctx.prepare_response_hashes.insert(0, other);
    for idx in 1u8..=4 {
        ctx.prepare_responses.insert(idx, vec![idx]);
        ctx.prepare_response_hashes.insert(idx, expected);
    }
    // 4 matching (no primary) < M=5
    assert!(!ctx.has_enough_prepare_responses());

    ctx.prepare_response_hashes.insert(0, expected);
    assert!(ctx.has_enough_prepare_responses()); // 5 matching including primary
}

#[test]
fn prepare_request_and_primary_response_do_not_double_count() {
    let validators = create_test_validators(7);
    let mut ctx = ConsensusContext::new(0, validators, Some(1), None);
    let expected = UInt256::from_bytes(&[0x11; 32]).expect("hash");
    ctx.preparation_hash = Some(expected);
    ctx.prepare_request_received = true;
    ctx.prepare_responses.insert(0, vec![0]);
    ctx.prepare_response_hashes.insert(0, expected);
    for idx in 1u8..=3 {
        ctx.prepare_responses.insert(idx, vec![idx]);
        ctx.prepare_response_hashes.insert(idx, expected);
    }
    // primary once + backups 1..=3 = 4 < 5
    assert_eq!(ctx.count_preparations(), 4);
    assert!(!ctx.has_enough_prepare_responses());

    ctx.prepare_responses.insert(4, vec![4]);
    ctx.prepare_response_hashes.insert(4, expected);
    assert!(ctx.has_enough_prepare_responses());
}

#[test]
fn current_view_commit_count_excludes_pending_and_other_views() {
    let mut ctx = ConsensusContext::new(1, create_test_validators(7), Some(0), None);
    for index in 0..4 {
        ctx.add_commit(index, 0, vec![index]).unwrap();
    }
    ctx.pending_commit_validators.insert(4);
    ctx.add_commit(5, 1, vec![5]).unwrap();
    assert_eq!(ctx.count_committed(), 6);
    assert_eq!(ctx.count_commits_for_current_view(), 4);
    assert!(!ctx.has_enough_commits());

    ctx.add_commit(4, 0, vec![4]).unwrap();
    assert_eq!(ctx.count_commits_for_current_view(), 5);
    assert!(ctx.has_enough_commits());

    ctx.reset_for_new_view(1, 1_000);
    assert_eq!(ctx.count_committed(), 6);
    // The stored future-view slot still awaits reconciliation with a proposal.
    assert!(ctx.proposed_block_hash.is_none());
    assert_eq!(ctx.count_commits_for_current_view(), 1);
    assert!(!ctx.has_enough_commits());
}

#[test]
fn change_view_count_uses_the_highest_target_per_validator() {
    let mut ctx = ConsensusContext::new(1, create_test_validators(4), Some(0), None);
    for (index, target) in [(0, 1), (1, 2), (2, 3), (2, 2)] {
        ctx.add_change_view(index, target, ChangeViewReason::Timeout, 100)
            .unwrap();
    }
    assert_eq!(ctx.count_change_views(1), 3);
    assert!(ctx.has_enough_change_views(1));
    ctx.reset_for_new_view(1, 200);
    assert_eq!(ctx.count_change_views(2), 2);
    assert!(!ctx.has_enough_change_views(2));
    assert_eq!(ctx.count_change_views(3), 1);
    ctx.add_change_view(0, 2, ChangeViewReason::Timeout, 300)
        .unwrap();
    assert_eq!(ctx.count_change_views(2), 3);
    assert!(ctx.has_enough_change_views(2));
}

#[test]
fn test_reset_for_new_view() {
    let validators = create_test_validators(7);
    let mut ctx = ConsensusContext::new(0, validators, Some(1), None);

    ctx.prepare_request_received = true;
    ctx.prepare_responses.insert(0, vec![0]);
    ctx.commits.insert(0, vec![0]);
    ctx.commit_view_numbers.insert(0, 0);

    ctx.reset_for_new_view(1, 1000);

    assert_eq!(ctx.view_number, 1);
    assert_eq!(ctx.view_start_time, 1000);
    assert!(!ctx.prepare_request_received);
    assert!(ctx.prepare_responses.is_empty());
    assert!(!ctx.commits.is_empty());
}

#[test]
fn test_timeout_calculation() {
    let validators = create_test_validators(7);
    // my_index = None → never primary, so the backup/backoff formula applies.
    let mut ctx = ConsensusContext::new(0, validators, None, None);

    // View 0: base << 1 = 30s (matches C# shift by ViewNumber+1)
    assert_eq!(ctx.get_timeout(), BLOCK_TIME_MS * 2);

    // View 1: base << 2 = 60s
    ctx.view_number = 1;
    assert_eq!(ctx.get_timeout(), BLOCK_TIME_MS * 4);

    // View 2: base << 3 = 120s
    ctx.view_number = 2;
    assert_eq!(ctx.get_timeout(), BLOCK_TIME_MS * 8);

    // No clamping: the shift keeps doubling per view (saturating far beyond).
    ctx.view_number = 10;
    assert_eq!(ctx.get_timeout(), BLOCK_TIME_MS * 2048);

    // A primary at view 0 starts with a single block time.
    let validators = create_test_validators(7);
    let mut ctx = ConsensusContext::new(0, validators, Some(0), None);
    assert_eq!(ctx.primary_index(), 0);
    ctx.view_number = 0;
    assert_eq!(ctx.get_timeout(), BLOCK_TIME_MS);

    // A primary at any higher view also starts with a single block time (C# InitializeConsensus).
    ctx.view_number = 2;
    let primary_at_view_2 = ctx.primary_index();
    ctx.my_index = Some(primary_at_view_2);
    assert!(ctx.is_primary());
    assert_eq!(ctx.get_timeout(), BLOCK_TIME_MS);
}

#[test]
fn test_change_timer_and_extend_timer_by_factor() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(0, validators, None, None);

    // Backup view 0 starts with 2 * block time (30 seconds).
    assert_eq!(ctx.get_timeout(), BLOCK_TIME_MS * 2);
    ctx.change_timer(1_000, BLOCK_TIME_MS * 2);
    assert!(!ctx.is_timed_out(31_000));

    // Remaining 20 seconds + (2 * 15 seconds / M=3) = 30 seconds.
    ctx.extend_timer_by_factor(11_000, 2);
    assert_eq!(ctx.view_start_time, 11_000);
    assert_eq!(ctx.get_timeout(), BLOCK_TIME_MS * 2);
    assert!(!ctx.is_timed_out(41_000));
    assert!(ctx.is_timed_out(41_001));

    // Requesting view 1 schedules the next view's 4 * block time deadline.
    ctx.change_timer_for_view(50_000, 1);
    assert_eq!(ctx.view_start_time, 50_000);
    assert_eq!(ctx.get_timeout(), BLOCK_TIME_MS * 4);
}

#[test]
fn test_save_and_load_roundtrip() {
    use std::env;

    // Create a test context with some state
    let validators = create_test_validators(7);
    let mut ctx = ConsensusContext::new(100, validators.clone(), None, Some(0));

    // Set up some consensus state
    ctx.view_number = 2;
    ctx.proposed_block_hash = Some(UInt256::from_bytes(&[1u8; 32]).unwrap());
    ctx.preparation_hash = Some(UInt256::from_bytes(&[9u8; 32]).unwrap());
    ctx.proposed_timestamp = 1234567890;
    ctx.proposed_tx_hashes = vec![
        UInt256::from_bytes(&[2u8; 32]).unwrap(),
        UInt256::from_bytes(&[3u8; 32]).unwrap(),
    ];
    ctx.nonce = 42;
    ctx.prepare_request_received = true;
    ctx.prepare_request_invocation = Some(vec![0x0c, 0x40, 0xaa]);
    ctx.prepare_responses.insert(1, vec![0xaa, 0xbb, 0xcc]);
    ctx.prepare_responses.insert(2, vec![0xdd, 0xee, 0xff]);
    ctx.prepare_response_hashes
        .insert(1, UInt256::from_bytes(&[0x10; 32]).unwrap());
    ctx.prepare_response_hashes
        .insert(2, UInt256::from_bytes(&[0x11; 32]).unwrap());
    ctx.commits.insert(0, vec![0x11, 0x22, 0x33]);
    ctx.commits.insert(1, vec![0x44, 0x55, 0x66]);
    ctx.commit_view_numbers.insert(0, 2);
    ctx.commit_view_numbers.insert(1, 2);
    ctx.commit_invocations.insert(0, vec![0x0c, 0x40, 0xbb]);
    ctx.commit_invocations.insert(1, vec![0x0c, 0x40, 0xcc]);
    ctx.change_views.insert(3, (3, ChangeViewReason::Timeout));
    ctx.change_views
        .insert(4, (3, ChangeViewReason::TxNotFound));
    ctx.change_view_invocations
        .insert(3, vec![0x0c, 0x40, 0xdd]);
    ctx.change_view_invocations
        .insert(4, vec![0x0c, 0x40, 0xee]);
    ctx.last_change_view_timestamps.insert(3, 1_111);
    ctx.last_change_view_timestamps.insert(4, 2_222);

    // Save to a temporary file
    let temp_dir = env::temp_dir();
    let temp_path = temp_dir.join("test_consensus_state.bin");

    ctx.save(&temp_path).expect("Failed to save context");

    // Load it back
    let loaded_ctx =
        ConsensusContext::load(&temp_path, validators, Some(0)).expect("Failed to load context");

    // Verify all persisted fields match
    assert_eq!(loaded_ctx.block_index, 100);
    assert_eq!(loaded_ctx.view_number, 2);
    assert_eq!(
        loaded_ctx.proposed_block_hash,
        Some(UInt256::from_bytes(&[1u8; 32]).unwrap())
    );
    assert_eq!(
        loaded_ctx.preparation_hash,
        Some(UInt256::from_bytes(&[9u8; 32]).unwrap())
    );
    assert_eq!(loaded_ctx.proposed_timestamp, 1234567890);
    assert_eq!(loaded_ctx.proposed_tx_hashes.len(), 2);
    assert_eq!(
        loaded_ctx.proposed_tx_hashes[0],
        UInt256::from_bytes(&[2u8; 32]).unwrap()
    );
    assert_eq!(
        loaded_ctx.proposed_tx_hashes[1],
        UInt256::from_bytes(&[3u8; 32]).unwrap()
    );
    assert_eq!(loaded_ctx.nonce, 42);
    assert!(loaded_ctx.prepare_request_received);
    assert_eq!(
        loaded_ctx.prepare_request_invocation,
        Some(vec![0x0c, 0x40, 0xaa])
    );
    assert_eq!(loaded_ctx.prepare_responses.len(), 2);
    assert_eq!(
        loaded_ctx.prepare_responses.get(&1),
        Some(&vec![0xaa, 0xbb, 0xcc])
    );
    assert_eq!(
        loaded_ctx.prepare_responses.get(&2),
        Some(&vec![0xdd, 0xee, 0xff])
    );
    assert_eq!(loaded_ctx.prepare_response_hashes.len(), 2);
    assert_eq!(
        loaded_ctx.prepare_response_hashes.get(&1),
        Some(&UInt256::from_bytes(&[0x10; 32]).unwrap())
    );
    assert_eq!(
        loaded_ctx.prepare_response_hashes.get(&2),
        Some(&UInt256::from_bytes(&[0x11; 32]).unwrap())
    );
    assert_eq!(loaded_ctx.commits.len(), 2);
    assert_eq!(loaded_ctx.commits.get(&0), Some(&vec![0x11, 0x22, 0x33]));
    assert_eq!(loaded_ctx.commits.get(&1), Some(&vec![0x44, 0x55, 0x66]));
    assert_eq!(loaded_ctx.commit_view_numbers.get(&0), Some(&2));
    assert_eq!(loaded_ctx.commit_view_numbers.get(&1), Some(&2));
    assert_eq!(
        loaded_ctx.commit_invocations.get(&0),
        Some(&vec![0x0c, 0x40, 0xbb])
    );
    assert_eq!(
        loaded_ctx.commit_invocations.get(&1),
        Some(&vec![0x0c, 0x40, 0xcc])
    );
    assert_eq!(loaded_ctx.change_views.len(), 2);
    assert_eq!(
        loaded_ctx.change_views.get(&3),
        Some(&(3, ChangeViewReason::Timeout))
    );
    assert_eq!(
        loaded_ctx.change_views.get(&4),
        Some(&(3, ChangeViewReason::TxNotFound))
    );
    assert_eq!(
        loaded_ctx.change_view_invocations.get(&3),
        Some(&vec![0x0c, 0x40, 0xdd])
    );
    assert_eq!(
        loaded_ctx.change_view_invocations.get(&4),
        Some(&vec![0x0c, 0x40, 0xee])
    );
    assert_eq!(loaded_ctx.last_change_view_timestamps.get(&3), Some(&1_111));
    assert_eq!(loaded_ctx.last_change_view_timestamps.get(&4), Some(&2_222));

    // Verify non-persisted fields are reset
    assert_eq!(loaded_ctx.state, ConsensusState::Initial);
    assert_eq!(loaded_ctx.view_start_time, 0);
    assert_eq!(loaded_ctx.expected_block_time, 0);
    assert!(loaded_ctx.last_seen_messages.is_empty());

    // Clean up
    let _ = std::fs::remove_file(&temp_path);
}

#[test]
fn test_save_empty_state() {
    use std::env;

    // Create a minimal context
    let validators = create_test_validators(4);
    let ctx = ConsensusContext::new(0, validators.clone(), None, None);

    // Save to a temporary file
    let temp_dir = env::temp_dir();
    let temp_path = temp_dir.join("test_consensus_empty.bin");

    ctx.save(&temp_path).expect("Failed to save empty context");

    // Load it back
    let loaded_ctx =
        ConsensusContext::load(&temp_path, validators, None).expect("Failed to load empty context");

    // Verify basic fields
    assert_eq!(loaded_ctx.block_index, 0);
    assert_eq!(loaded_ctx.view_number, 0);
    assert_eq!(loaded_ctx.proposed_block_hash, None);
    assert!(!loaded_ctx.prepare_request_received);
    assert!(loaded_ctx.prepare_responses.is_empty());
    assert!(loaded_ctx.prepare_response_hashes.is_empty());
    assert!(loaded_ctx.commits.is_empty());
    assert!(loaded_ctx.change_views.is_empty());
    assert!(loaded_ctx.change_view_invocations.is_empty());
    assert!(loaded_ctx.commit_invocations.is_empty());
    assert!(loaded_ctx.prepare_request_invocation.is_none());
    assert!(loaded_ctx.commit_view_numbers.is_empty());

    // Clean up
    let _ = std::fs::remove_file(&temp_path);
}

#[test]
fn test_save_atomic_write() {
    use std::env;

    let validators = create_test_validators(4);
    let ctx = ConsensusContext::new(42, validators, Some(1), None);

    let temp_dir = env::temp_dir();
    let temp_path = temp_dir.join("test_consensus_atomic.bin");

    // Save should succeed
    ctx.save(&temp_path).expect("Failed to save");

    // Verify the temp file is cleaned up
    let temp_tmp_path = std::path::PathBuf::from(format!("{}.tmp", temp_path.display()));
    assert!(!temp_tmp_path.exists(), "Temp file should be cleaned up");

    // Verify the final file exists
    assert!(temp_path.exists(), "Final file should exist");

    // Clean up
    let _ = std::fs::remove_file(&temp_path);
}

#[test]
fn test_load_nonexistent_file() {
    use std::env;

    let validators = create_test_validators(4);
    let temp_dir = env::temp_dir();
    let nonexistent_path = temp_dir.join("nonexistent_consensus_state.bin");

    // Should return an IO error
    let result = ConsensusContext::load(&nonexistent_path, validators, None);
    assert!(result.is_err());
    match result {
        Err(ConsensusError::Io(_)) => {} // Expected
        _ => panic!("Expected Io"),
    }
}

#[test]
fn test_load_corrupted_file() {
    use std::env;

    let validators = create_test_validators(4);
    let temp_dir = env::temp_dir();
    let corrupted_path = temp_dir.join("test_consensus_corrupted.bin");

    // Write garbage data
    std::fs::write(&corrupted_path, b"this is not valid persisted state data")
        .expect("Failed to write corrupted file");

    // Should return a serialization error
    let result = ConsensusContext::load(&corrupted_path, validators, None);
    assert!(result.is_err());
    match result {
        Err(ConsensusError::SerializationError(_)) => {} // Expected
        _ => panic!("Expected SerializationError"),
    }

    // Clean up
    let _ = std::fs::remove_file(&corrupted_path);
}

#[test]
fn test_count_committed() {
    let validators = create_test_validators(7);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);

    // Initially no commits
    assert_eq!(ctx.count_committed(), 0);

    // Add some commits
    ctx.commits.insert(0, vec![0x11]);
    assert_eq!(ctx.count_committed(), 1);

    ctx.commits.insert(1, vec![0x22]);
    ctx.commits.insert(2, vec![0x33]);
    assert_eq!(ctx.count_committed(), 3);
}

#[test]
fn test_count_failed_empty() {
    let validators = create_test_validators(7);
    let ctx = ConsensusContext::new(100, validators, Some(0), None);

    // A context that has not started a round has no failure history yet.
    assert_eq!(ctx.count_failed(), 0);
}
