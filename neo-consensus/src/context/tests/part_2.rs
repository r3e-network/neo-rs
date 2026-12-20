#![allow(dead_code, unused_imports)]

use super::super::*;
use super::*;
use crate::test_support::create_test_validators;

#[test]
fn test_count_failed_with_old_messages() {
    let validators = create_test_validators(7);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);

    // Simulate messages from validators at different block heights
    ctx.last_seen_messages.insert(0, 100); // Current block - not failed
    ctx.last_seen_messages.insert(1, 99); // Previous block - not failed
    ctx.last_seen_messages.insert(2, 98); // Old block (< 99) - FAILED
    ctx.last_seen_messages.insert(3, 95); // Very old block - FAILED
    // Validators 4, 5, 6 have no messages - FAILED

    // Failed: validators 2, 3, 4, 5, 6 = 5 validators
    assert_eq!(ctx.count_failed(), 5);
}

#[test]
fn test_count_failed_threshold() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(10, validators, Some(0), None);

    // Block 10, threshold is 9 (block_index - 1)
    // Messages at block 9 or higher are OK
    // Messages at block 8 or lower are failed

    ctx.last_seen_messages.insert(0, 10); // OK
    ctx.last_seen_messages.insert(1, 9); // OK (exactly at threshold)
    ctx.last_seen_messages.insert(2, 8); // FAILED (< threshold)
    // Validator 3 has no message - FAILED

    assert_eq!(ctx.count_failed(), 2); // Validators 2 and 3
}

#[test]
fn test_more_than_f_nodes_committed_or_lost() {
    // 7 validators: f = 2, M = 5
    let validators = create_test_validators(7);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);

    // Initially: committed=0, failed=0, total=0, f=2
    // 0 > 2? No
    assert!(!ctx.more_than_f_nodes_committed_or_lost());

    // Add 2 commits: committed=2, failed=0, total=2, f=2
    // 2 > 2? No
    ctx.commits.insert(0, vec![0x11]);
    ctx.commits.insert(1, vec![0x22]);
    assert!(!ctx.more_than_f_nodes_committed_or_lost());

    // Add 1 more commit: committed=3, failed=0, total=3, f=2
    // 3 > 2? Yes - SHOULD REQUEST RECOVERY
    ctx.commits.insert(2, vec![0x33]);
    assert!(ctx.more_than_f_nodes_committed_or_lost());
}

#[test]
fn test_not_accepting_payloads_due_to_view_changing() {
    // 4 validators: f = 1, M = 3
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(1), None);

    assert!(!ctx.view_changing());
    assert!(!ctx.not_accepting_payloads_due_to_view_changing());

    // Simulate requesting a view change.
    ctx.change_views.insert(1, (1, ChangeViewReason::Timeout));
    assert!(ctx.view_changing());
    assert!(ctx.not_accepting_payloads_due_to_view_changing());

    // If more than F nodes committed or are lost, accept payloads again.
    ctx.commits.insert(0, vec![0x11]);
    ctx.commits.insert(2, vec![0x22]);
    assert!(ctx.more_than_f_nodes_committed_or_lost());
    assert!(!ctx.not_accepting_payloads_due_to_view_changing());
}

#[test]
fn test_more_than_f_nodes_with_failed() {
    // 7 validators: f = 2, M = 5
    let validators = create_test_validators(7);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);

    // Simulate 2 commits and 1 failed node
    ctx.commits.insert(0, vec![0x11]);
    ctx.commits.insert(1, vec![0x22]);

    ctx.last_seen_messages.insert(0, 100);
    ctx.last_seen_messages.insert(1, 100);
    ctx.last_seen_messages.insert(2, 100);
    ctx.last_seen_messages.insert(3, 100);
    ctx.last_seen_messages.insert(4, 100);
    ctx.last_seen_messages.insert(5, 100);
    ctx.last_seen_messages.insert(6, 95); // Old message - FAILED

    // committed=2, failed=1, total=3, f=2
    // 3 > 2? Yes - SHOULD REQUEST RECOVERY
    assert_eq!(ctx.count_committed(), 2);
    assert_eq!(ctx.count_failed(), 1);
    assert!(ctx.more_than_f_nodes_committed_or_lost());
}

#[test]
fn test_more_than_f_nodes_edge_case() {
    // 4 validators: f = 1, M = 3
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(50, validators, Some(0), None);

    // committed=1, failed=0, total=1, f=1
    // 1 > 1? No
    ctx.commits.insert(0, vec![0x11]);
    assert!(!ctx.more_than_f_nodes_committed_or_lost());

    // committed=1, failed=1, total=2, f=1
    // 2 > 1? Yes - SHOULD REQUEST RECOVERY
    ctx.last_seen_messages.insert(0, 50);
    ctx.last_seen_messages.insert(1, 50);
    ctx.last_seen_messages.insert(2, 50);
    ctx.last_seen_messages.insert(3, 45); // Old - FAILED

    assert_eq!(ctx.count_failed(), 1);
    assert!(ctx.more_than_f_nodes_committed_or_lost());
}

#[test]
fn test_update_last_seen_message() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);

    assert!(ctx.last_seen_messages.is_empty());

    ctx.update_last_seen_message(0, 100);
    assert_eq!(ctx.last_seen_messages.get(&0), Some(&100));

    ctx.update_last_seen_message(1, 101);
    assert_eq!(ctx.last_seen_messages.get(&1), Some(&101));

    // Update existing entry
    ctx.update_last_seen_message(0, 102);
    assert_eq!(ctx.last_seen_messages.get(&0), Some(&102));

    // Older block messages must not regress liveness.
    ctx.update_last_seen_message(0, 99);
    assert_eq!(ctx.last_seen_messages.get(&0), Some(&102));
}

#[test]
fn reset_for_new_block_and_view_keeps_self_alive_and_preserves_bft_tolerance() {
    let validators = create_test_validators(4); // f = 1
    let mut ctx = ConsensusContext::new(1, validators, Some(0), None);

    // Block 1: all 4 validators initialized; self is at 1, peers at 0.
    ctx.reset_for_new_block(1, 1000);
    assert_eq!(ctx.last_seen_messages.get(&0), Some(&1));
    assert_eq!(ctx.count_failed(), 0);

    // Peers 1 and 2 participate in blocks 1..3; peer 3 is offline from the start.
    for block in 2..=4 {
        ctx.update_last_seen_message(1, block - 1);
        ctx.update_last_seen_message(2, block - 1);
        ctx.reset_for_new_block(block, u64::from(block) * 1000);
        // Self (index 0) must remain alive at `block`; only offline peer 3 counts as failed.
        assert_eq!(ctx.last_seen_messages.get(&0), Some(&block));
        assert_eq!(ctx.count_failed(), 1);
        assert!(!ctx.more_than_f_nodes_committed_or_lost());
    }

    // View change must also preserve self liveness.
    ctx.reset_for_new_view(1, 5000);
    assert_eq!(ctx.last_seen_messages.get(&0), Some(&4));
    assert_eq!(ctx.count_failed(), 1);
}

#[test]
fn update_validators_remaps_liveness_by_public_key_on_rotation() {
    use neo_cryptography::{ECCurve, ECPoint, Secp256r1Crypto};

    let all_five: Vec<ValidatorInfo> = (0u8..5)
        .map(|i| {
            let mut key = [0u8; 32];
            key[31] = i + 1;
            let pubkey = Secp256r1Crypto::derive_public_key(&key).expect("pubkey");
            let point = ECPoint::new(ECCurve::Secp256r1, pubkey.clone()).expect("ecpoint");
            ValidatorInfo {
                index: i,
                public_key: point,
                script_hash: neo_primitives::UInt160::from([i + 1; 20]),
            }
        })
        .collect();
    let mut rotated = all_five[..4].to_vec();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut service = crate::ConsensusService::new(0x42, rotated.clone(), Some(0), vec![1; 32], tx);
    service
        .start(10, 1000, UInt256::zero(), 0)
        .expect("start consensus");
    service
        .start(12, 2000, UInt256::zero(), 0)
        .expect("advance to block 12");
    // Validator 2 stays at height 9 (stale); validator 0 (self) is at 12.
    assert_eq!(service.context().last_seen_messages.get(&2), Some(&9));
    assert_eq!(service.context().last_seen_messages.get(&0), Some(&12));

    // Rotate validator set: validator 0 stays at index 0; previous validator 2
    // moves to index 1; brand-new validator (all_five[4]) takes index 2.
    let old_v2_pk = rotated[2].public_key.clone();
    let old_v2_hash = rotated[2].script_hash;
    rotated[1].public_key = old_v2_pk;
    rotated[1].script_hash = old_v2_hash;
    rotated[2].public_key = all_five[4].public_key.clone();
    rotated[2].script_hash = all_five[4].script_hash;

    service.update_validators(rotated, Some(0));
    // Carried-over validator moved from index 2 to index 1 keeps its recorded height 9.
    assert_eq!(service.context().last_seen_messages.get(&1), Some(&9));
    // Newly elected validator at index 2 starts at block_index - 1 (11), not stale 9.
    assert_eq!(service.context().last_seen_messages.get(&2), Some(&11));
    // Local validator remains alive at current block 12.
    assert_eq!(service.context().last_seen_messages.get(&0), Some(&12));
}

#[test]
fn test_message_hash_caching() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);

    // Create test message hashes
    let hash1 = UInt256::from_bytes(&[1u8; 32]).unwrap();
    let hash2 = UInt256::from_bytes(&[2u8; 32]).unwrap();

    // Initially, no messages have been seen
    assert!(!ctx.has_seen_message(&hash1));
    assert!(!ctx.has_seen_message(&hash2));

    // Mark hash1 as seen
    ctx.mark_message_seen(&hash1);
    assert!(ctx.has_seen_message(&hash1));
    assert!(!ctx.has_seen_message(&hash2));

    // Mark hash2 as seen
    ctx.mark_message_seen(&hash2);
    assert!(ctx.has_seen_message(&hash1));
    assert!(ctx.has_seen_message(&hash2));

    // Marking the same hash again should be idempotent
    ctx.mark_message_seen(&hash1);
    assert!(ctx.has_seen_message(&hash1));
}

#[test]
fn test_recovery_response_hash_cache_is_independent() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);
    let hash = UInt256::from_bytes(&[7u8; 32]).unwrap();

    ctx.mark_message_seen(&hash);
    assert!(!ctx.has_sent_recovery_response(&hash));
    ctx.mark_recovery_response_sent(&hash);
    assert!(ctx.has_sent_recovery_response(&hash));

    ctx.reset_for_new_block(101, 2000);
    assert!(!ctx.has_seen_message(&hash));
    assert!(!ctx.has_sent_recovery_response(&hash));
}

#[test]
fn test_extend_timer_does_not_change_view_changing_or_commit_timer() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);
    ctx.change_timer(1000, 5000);
    ctx.change_views.insert(0, (1, ChangeViewReason::Timeout));
    ctx.extend_timer_by_factor(2000, 4);
    assert_eq!(ctx.view_start_time, 1000);
    assert_eq!(ctx.get_timeout(), 5000);

    ctx.change_views.clear();
    ctx.commits.insert(0, vec![1]);
    ctx.extend_timer_by_factor(2000, 4);
    assert_eq!(ctx.view_start_time, 1000);
    assert_eq!(ctx.get_timeout(), 5000);
}

#[test]
fn test_message_cache_cleared_on_new_block() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);

    // Add some message hashes
    let hash1 = UInt256::from_bytes(&[1u8; 32]).unwrap();
    let hash2 = UInt256::from_bytes(&[2u8; 32]).unwrap();
    ctx.mark_message_seen(&hash1);
    ctx.mark_message_seen(&hash2);

    assert!(ctx.has_seen_message(&hash1));
    assert!(ctx.has_seen_message(&hash2));

    // Reset for new block should clear the cache
    ctx.reset_for_new_block(101, 2000);

    assert!(!ctx.has_seen_message(&hash1));
    assert!(!ctx.has_seen_message(&hash2));
    assert_eq!(ctx.block_index, 101);
}

#[test]
fn test_message_cache_not_cleared_on_view_change() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);

    // Add some message hashes
    let hash1 = UInt256::from_bytes(&[1u8; 32]).unwrap();
    ctx.mark_message_seen(&hash1);
    assert!(ctx.has_seen_message(&hash1));

    // Reset for new view should NOT clear the message cache
    // (messages are still valid within the same block)
    ctx.reset_for_new_view(1, 1000);

    assert!(ctx.has_seen_message(&hash1));
    assert_eq!(ctx.view_number, 1);
}

#[test]
fn test_message_cache_prevents_replay() {
    let validators = create_test_validators(7);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);

    // Simulate receiving the same message twice
    let msg_hash = UInt256::from_bytes(&[0xaa; 32]).unwrap();

    // First time: message is new
    assert!(!ctx.has_seen_message(&msg_hash));
    ctx.mark_message_seen(&msg_hash);

    // Second time: message is duplicate (replay attack)
    assert!(ctx.has_seen_message(&msg_hash));
}

#[test]
fn test_message_cache_lru_limit() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);

    for i in 0..MAX_MESSAGE_CACHE_SIZE {
        ctx.mark_message_seen(&message_hash(i as u32));
    }

    let first_hash = message_hash(0);
    let second_hash = message_hash(1);
    assert!(ctx.has_seen_message(&first_hash));
    assert!(ctx.has_seen_message(&second_hash));
    assert_eq!(ctx.seen_message_hashes.len(), MAX_MESSAGE_CACHE_SIZE);

    let overflow_hash = message_hash(MAX_MESSAGE_CACHE_SIZE as u32);
    ctx.mark_message_seen(&overflow_hash);

    assert!(!ctx.has_seen_message(&first_hash));
    assert!(ctx.has_seen_message(&second_hash));
    assert!(ctx.has_seen_message(&overflow_hash));
    assert_eq!(ctx.seen_message_hashes.len(), MAX_MESSAGE_CACHE_SIZE);
}

#[test]
fn test_message_cache_duplicate_and_contains_do_not_refresh_lru_order() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);

    for i in 0..MAX_MESSAGE_CACHE_SIZE {
        ctx.mark_message_seen(&message_hash(i as u32));
    }

    let first_hash = message_hash(0);
    let second_hash = message_hash(1);
    assert!(ctx.has_seen_message(&first_hash));
    ctx.mark_message_seen(&first_hash);

    let overflow_hash = message_hash(MAX_MESSAGE_CACHE_SIZE as u32);
    ctx.mark_message_seen(&overflow_hash);

    assert!(!ctx.has_seen_message(&first_hash));
    assert!(ctx.has_seen_message(&second_hash));
    assert!(ctx.has_seen_message(&overflow_hash));
}

#[test]
fn commit_signing_waits_for_proposed_transactions() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);
    ctx.proposed_block_hash = Some(UInt256::zero());
    ctx.preparation_hash = Some(UInt256::zero());
    ctx.proposed_tx_hashes = vec![UInt256::from([0x11; 32])];

    assert!(
        !ctx.can_sign_commit(),
        "must not sign a commit before the proposed transactions are present"
    );

    ctx.mark_transactions_available();
    assert!(ctx.can_sign_commit());
}

#[test]
fn recovered_non_empty_proposal_requires_transaction_revalidation() {
    let validators = create_test_validators(4);
    let mut original = ConsensusContext::new(100, validators.clone(), Some(0), None);
    original.proposed_block_hash = Some(UInt256::from([0x21; 32]));
    original.preparation_hash = Some(UInt256::from([0x22; 32]));
    original.proposed_tx_hashes = vec![UInt256::from([0x23; 32])];
    original.mark_transactions_available();

    let encoded = original.to_bytes().expect("serialize recovery state");
    let mut recovered =
        ConsensusContext::from_bytes(&encoded, validators, Some(0)).expect("recover context");

    assert!(!recovered.transactions_available);
    assert!(!recovered.can_sign_commit());
    recovered.mark_transactions_available();
    assert!(recovered.can_sign_commit());
}

#[test]
fn recovered_empty_proposal_does_not_require_transaction_revalidation() {
    let validators = create_test_validators(4);
    let mut original = ConsensusContext::new(100, validators.clone(), Some(0), None);
    original.proposed_block_hash = Some(UInt256::from([0x31; 32]));
    original.preparation_hash = Some(UInt256::from([0x32; 32]));

    let encoded = original.to_bytes().expect("serialize recovery state");
    let recovered =
        ConsensusContext::from_bytes(&encoded, validators, Some(0)).expect("recover context");

    assert!(recovered.proposed_tx_hashes.is_empty());
    assert!(recovered.can_sign_commit());
}

#[test]
fn commit_persistence_permit_binds_exact_recovery_record() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);
    let proposal_hash = UInt256::from([0x41; 32]);
    let signature = vec![0x42; 64];
    ctx.proposed_block_hash = Some(proposal_hash);
    ctx.add_commit(0, 0, signature.clone())
        .expect("local commit");

    let permit = ctx
        .commit_persistence_permit()
        .expect("build permit")
        .expect("local permit");
    assert!(permit.validate().is_ok());
    assert!(permit.covers_commit(100, 0, 0, &signature));
    assert!(!permit.covers_commit(100, 1, 0, &signature));

    let mut tampered = permit;
    tampered.recovery_state[0] ^= 1;
    assert!(tampered.validate().is_err());
}

#[test]
fn sealed_commit_permit_survives_view_change_for_recovery_relay() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);
    let proposal_hash = UInt256::from([0x51; 32]);
    let signature = vec![0x52; 64];
    ctx.proposed_block_hash = Some(proposal_hash);
    ctx.add_commit(0, 0, signature.clone())
        .expect("local commit");
    ctx.seal_commit_persistence_permit().expect("seal permit");

    ctx.reset_for_new_view(1, 2_000);
    let permit = ctx
        .commit_persistence_permit()
        .expect("load sealed permit")
        .expect("earlier-view permit");

    assert!(permit.covers_commit(100, 0, 0, &signature));
    assert_eq!(permit.proposal_hash, proposal_hash);
}

#[test]
fn durable_recovery_write_failure_is_reported() {
    let path = std::env::temp_dir().join(format!(
        "neo-consensus-durable-failure-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("create blocking directory");

    let result = ConsensusContext::save_bytes_durable(&path, b"recovery-state");
    assert!(
        result.is_err(),
        "a directory cannot become a recovery record"
    );

    let _ = std::fs::remove_dir_all(&path);
    let _ = std::fs::remove_file(std::format!("{}.tmp", path.display()));
}

#[test]
fn rejected_message_suppression_lapses_at_ttl_boundary() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(0, validators, None, None);
    let hash = message_hash(1);

    // Nothing is suppressed before a rejection is recorded.
    assert!(!ctx.has_recently_rejected_message(&hash, 1_000));

    ctx.mark_message_rejected(&hash, 1_000);
    assert!(ctx.has_recently_rejected_message(&hash, 1_000));
    assert!(
        ctx.has_recently_rejected_message(&hash, 1_000 + REJECTED_MESSAGE_TTL_MS - 1),
        "suppression must hold for the whole TTL window"
    );
    // Exactly at the TTL the suppression lapses so a retransmission carrying
    // a valid signature over the same unsigned data is verifiable again.
    assert!(
        !ctx.has_recently_rejected_message(&hash, 1_000 + REJECTED_MESSAGE_TTL_MS),
        "suppression must not outlive the TTL"
    );

    // Rejection after expiry slides the window forward from the new time.
    ctx.mark_message_rejected(&hash, 5_000 + REJECTED_MESSAGE_TTL_MS);
    assert!(
        ctx.has_recently_rejected_message(&hash, 5_000 + 2 * REJECTED_MESSAGE_TTL_MS - 1),
        "renewed rejection restarts the TTL window"
    );
}

#[test]
fn rejected_message_cache_is_bounded_and_fail_closed() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(0, validators, None, None);

    // Insert one hash more than the capacity: the LRU must evict the oldest
    // rejection, never grow beyond the hard bound.
    let evicted = message_hash(0);
    ctx.mark_message_rejected(&evicted, 1_000);
    for i in 1..=MAX_REJECTED_MESSAGE_CACHE_SIZE {
        ctx.mark_message_rejected(&message_hash(i as u32), 1_000);
    }

    assert_eq!(
        ctx.rejected_message_hashes.len(),
        MAX_REJECTED_MESSAGE_CACHE_SIZE,
        "rejected-message cache must never exceed its capacity"
    );
    // Fail-closed on eviction: the evicted hash degrades to a single extra
    // secp256r1 verification if replayed — it can never be accepted.
    assert!(!ctx.has_recently_rejected_message(&evicted, 1_000));
    assert!(ctx.has_recently_rejected_message(&message_hash(1), 1_000));
}

#[test]
fn add_commit_rejects_cross_view_overwrite_at_same_height() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(0), None);
    let sig_v0 = vec![0x42; 64];
    ctx.add_commit(0, 0, sig_v0.clone()).expect("view-0 commit");
    assert!(ctx.has_sent_commit());

    ctx.reset_for_new_view(1, 2_000);
    assert!(ctx.has_sent_commit());
    assert!(matches!(
        ctx.add_commit(0, 1, vec![0x99; 64]),
        Err(crate::ConsensusError::AlreadyReceived(0))
    ));
    assert_eq!(
        ctx.commits.get(&0).map(Vec::as_slice),
        Some(sig_v0.as_slice())
    );
    assert_eq!(ctx.commit_view_numbers.get(&0).copied(), Some(0));
}

#[test]
fn decode_state_rejects_oversized_recovery_payload() {
    let validators = create_test_validators(4);
    let oversized = vec![0u8; 16 * 1024 * 1024 + 1];
    assert!(ConsensusContext::from_bytes(&oversized, validators, Some(0)).is_err());
}

#[test]
fn binary_persisted_state_roundtrips_and_rejects_bad_magic_or_trailing_bytes() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(42, validators.clone(), Some(1), None);
    ctx.view_number = 2;
    ctx.proposed_block_hash = Some(message_hash(7));
    ctx.preparation_hash = Some(message_hash(8));
    ctx.proposed_timestamp = 1_700_000_000_000;
    ctx.proposed_tx_hashes = vec![message_hash(9), message_hash(10)];
    ctx.nonce = 0xDEAD_BEEF;
    ctx.prepare_request_received = true;
    ctx.prepare_responses.insert(2, vec![0xAA; 64]);
    ctx.prepare_response_hashes.insert(2, message_hash(8));
    ctx.commits.insert(1, vec![0xBB; 64]);
    ctx.commit_view_numbers.insert(1, 2);
    ctx.change_views
        .insert(3, (3, crate::ChangeViewReason::Timeout));
    ctx.prepare_request_invocation = Some(vec![0x0C, 0x01]);
    ctx.change_view_invocations.insert(3, vec![0x0C, 0x02]);
    ctx.last_change_view_timestamps.insert(3, 1_700_000_000_111);
    ctx.commit_invocations.insert(1, vec![0x0C, 0x03]);
    ctx.last_change_views.insert(
        3,
        crate::context::LastChangeViewEntry {
            original_view: 1,
            timestamp: 1_700_000_000_111,
            invocation_script: vec![0x0C, 0x04],
        },
    );

    let encoded = ctx.to_bytes().expect("encode binary state");
    assert!(encoded.starts_with(b"NCON\x01"));
    let restored = ConsensusContext::from_bytes(&encoded, validators.clone(), Some(1))
        .expect("decode binary state");
    assert_eq!(restored.block_index, 42);
    assert_eq!(restored.view_number, 2);
    assert_eq!(restored.proposed_block_hash, Some(message_hash(7)));
    assert_eq!(restored.proposed_tx_hashes.len(), 2);
    assert_eq!(restored.nonce, 0xDEAD_BEEF);
    assert_eq!(
        restored.commits.get(&1).map(Vec::as_slice),
        Some(&[0xBB; 64][..])
    );
    assert!(restored.local_commit_persistence.is_some());

    // Deterministic re-encode.
    assert_eq!(restored.to_bytes().expect("re-encode"), encoded);

    // Reject trailing bytes and bad magic.
    let mut trailing = encoded.clone();
    trailing.push(0x00);
    assert!(ConsensusContext::from_bytes(&trailing, validators.clone(), Some(1)).is_err());

    let mut bad_magic = encoded;
    bad_magic[0] = b'X';
    assert!(ConsensusContext::from_bytes(&bad_magic, validators, Some(1)).is_err());
}
