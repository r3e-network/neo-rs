//! Consensus Integration Tests
//!
//! End-to-end tests for the dBFT consensus protocol implementation.
//! Tests cover:
//! - Consensus service lifecycle
//! - Block proposal flow
//! - PrepareRequest/PrepareResponse/Commit message handling
//! - View change mechanism
//! - Recovery message processing
//! - Signature verification

mod common;

use common::TestConsensusSigner;
use neo_consensus::{
    ConsensusContext, ConsensusEvent, ConsensusMessageType, ConsensusPayload, ConsensusService,
    ValidatorInfo, messages::RecoveryMessage,
};
use neo_cryptography::{ECCurve, ECPoint};
use neo_primitives::{UInt160, UInt256};
use std::sync::Arc;
use tokio::sync::mpsc;

// ============================================================================
// Test Helpers
// ============================================================================

fn create_test_validators(count: usize) -> Vec<ValidatorInfo> {
    (0..count)
        .map(|i| ValidatorInfo {
            index: i as u8,
            public_key: ECPoint::infinity(ECCurve::Secp256r1),
            script_hash: UInt160::zero(),
        })
        .collect()
}

fn create_consensus_service(
    validator_index: Option<u8>,
    validator_count: usize,
) -> (ConsensusService, mpsc::Receiver<ConsensusEvent>) {
    let (tx, rx) = mpsc::channel(100);
    let validators = create_test_validators(validator_count);
    let private_key = vec![15u8; 32]; // Valid test key (payload signing is fail-closed)

    let mut service = ConsensusService::new(
        0x4E454F, // NEO network magic
        validators,
        validator_index,
        private_key,
        tx,
    );
    service.set_signer(Some(Arc::new(TestConsensusSigner::new([15u8; 32]))));

    (service, rx)
}

// ============================================================================
// Consensus Service Lifecycle Tests
// ============================================================================

#[tokio::test]
async fn test_consensus_service_creation() {
    let (service, _rx) = create_consensus_service(Some(0), 7);

    assert!(!service.is_running());
    assert_eq!(service.context().validator_count(), 7);
}

#[tokio::test]
async fn test_consensus_service_start() {
    let (mut service, _rx) = create_consensus_service(Some(0), 7);

    let result = service.start(100, 1000, UInt256::zero(), 0);
    assert!(result.is_ok());
    assert!(service.is_running());
    assert_eq!(service.context().block_index, 100);
}

#[tokio::test]
async fn test_consensus_not_validator_cannot_start() {
    let (mut service, _rx) = create_consensus_service(None, 7);

    let result = service.start(100, 1000, UInt256::zero(), 0);
    assert!(result.is_err());
    assert!(!service.is_running());
}

#[tokio::test]
async fn test_consensus_primary_calculation() {
    let (mut service, _rx) = create_consensus_service(Some(0), 7);

    // Block 0, view 0 -> validator 0 is primary
    service.start(0, 1000, UInt256::zero(), 0).unwrap();
    assert!(service.context().is_primary());

    // Block 1, view 0 -> validator 1 is primary
    service.start(1, 1000, UInt256::zero(), 0).unwrap();
    assert!(!service.context().is_primary());
}

#[tokio::test]
async fn test_consensus_validator_count() {
    // For n=7 validators
    let (service, _rx) = create_consensus_service(Some(0), 7);
    assert_eq!(service.context().validator_count(), 7);

    // For n=4 validators
    let (service, _rx) = create_consensus_service(Some(0), 4);
    assert_eq!(service.context().validator_count(), 4);

    // For n=1 validator
    let (service, _rx) = create_consensus_service(Some(0), 1);
    assert_eq!(service.context().validator_count(), 1);
}

// ============================================================================
// Message Processing Tests
// ============================================================================

#[tokio::test]
async fn test_consensus_wrong_block_index_rejected() {
    let (mut service, _rx) = create_consensus_service(Some(1), 7);
    service.start(100, 1000, UInt256::zero(), 0).unwrap();

    // Create payload for wrong block
    let payload = ConsensusPayload::new(
        0x4E454F,
        50, // Wrong block index
        0,
        0,
        ConsensusMessageType::PrepareRequest,
        vec![],
    );

    let result = service.process_message(payload);
    assert!(result.is_err());
}

#[tokio::test]
async fn test_consensus_wrong_view_ignored_without_state_pollution() {
    let (mut service, _rx) = create_consensus_service(Some(1), 7);
    service.start(100, 1000, UInt256::zero(), 0).unwrap();
    let last_seen_before = service.context().last_seen_messages.clone();

    // PrepareResponse from another view is an admissible network message but
    // must be ignored by the current round before handler/state mutation.
    let payload = ConsensusPayload::new(
        0x4E454F,
        100,
        0,
        5, // Future/off-view number relative to the current view 0
        ConsensusMessageType::PrepareResponse,
        vec![],
    );

    assert!(service.process_message(payload.clone()).is_ok());
    assert!(service.process_message(payload).is_ok());
    assert_eq!(service.context().view_number, 0);
    assert!(service.context().prepare_responses.is_empty());
    assert!(service.context().prepare_response_hashes.is_empty());
    assert_eq!(service.context().last_seen_messages, last_seen_before);
}

#[tokio::test]
async fn test_consensus_prepare_request_from_non_primary_rejected() {
    let (mut service, _rx) = create_consensus_service(Some(1), 7);
    service.start(100, 1000, UInt256::zero(), 0).unwrap();

    // Block 100, view 0 -> primary is validator (100 % 7) = 2
    // Sending PrepareRequest from validator 5 (not primary) should fail
    let payload = ConsensusPayload::new(
        0x4E454F,
        100,
        5, // Not the primary
        0,
        ConsensusMessageType::PrepareRequest,
        vec![],
    );

    let result = service.process_message(payload);
    assert!(result.is_err());
}

// ============================================================================
// Block Proposal Flow Tests
// ============================================================================

#[tokio::test]
async fn test_primary_requests_transactions_on_start() {
    let (mut service, mut rx) = create_consensus_service(Some(0), 7);

    // Start consensus for block 0 where validator 0 is primary
    service.start(0, 1000, UInt256::zero(), 0).unwrap();

    // The primary proposal is dispatched by the initial timer, not by start().
    service.on_timer_tick(16_001).unwrap();

    // Primary should request transactions
    let event = tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv())
        .await
        .expect("timeout")
        .expect("event");

    match event {
        ConsensusEvent::RequestTransactions {
            block_index,
            max_count,
        } => {
            assert_eq!(block_index, 0);
            assert!(max_count > 0);
        }
        _ => panic!("Expected RequestTransactions event"),
    }
}

#[tokio::test]
async fn test_transactions_received_triggers_prepare_request() {
    let (mut service, mut rx) = create_consensus_service(Some(0), 7);
    service.start(0, 1000, UInt256::zero(), 0).unwrap();

    // Advance past the initial primary timer before draining the request.
    service.on_timer_tick(16_001).unwrap();

    // Drain the RequestTransactions event emitted after the timer fires
    let _ = rx.recv().await;

    // Simulate receiving transactions
    let tx_hashes = vec![UInt256::from([0x01u8; 32]), UInt256::from([0x02u8; 32])];

    service.on_transactions_received(tx_hashes).unwrap();

    // Should broadcast PrepareRequest
    let event = tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv())
        .await
        .expect("timeout")
        .expect("event");

    match event {
        ConsensusEvent::BroadcastMessage(payload) => {
            assert_eq!(payload.message_type, ConsensusMessageType::PrepareRequest);
            assert_eq!(payload.block_index, 0);
            assert_eq!(payload.validator_index, 0);
        }
        _ => panic!("Expected BroadcastMessage event"),
    }
}

// ============================================================================
// View Change Tests
// ============================================================================

#[tokio::test]
async fn test_timeout_triggers_view_change() {
    let (mut service, mut rx) = create_consensus_service(Some(1), 7);
    service.start(100, 1000, UInt256::zero(), 0).unwrap();

    // Simulate timeout by calling on_timer_tick with future timestamp
    let future_time = 1000 + 60_000; // 60 seconds later
    service.on_timer_tick(future_time).unwrap();

    // Should broadcast ChangeView message
    let event = tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv())
        .await
        .expect("timeout")
        .expect("event");

    match event {
        ConsensusEvent::BroadcastMessage(payload) => {
            assert_eq!(payload.message_type, ConsensusMessageType::ChangeView);
        }
        _ => panic!("Expected BroadcastMessage with ChangeView"),
    }
}

// ============================================================================
// Recovery Message Tests
// ============================================================================

#[tokio::test]
async fn test_recovery_message_creation() {
    // Create a recovery message
    let msg = RecoveryMessage::new(100, 0, 1);

    assert_eq!(msg.block_index, 100);
    assert_eq!(msg.view_number, 0);
    assert_eq!(msg.validator_index, 1);
    assert!(msg.preparation_messages.is_empty());
    assert!(msg.commit_messages.is_empty());
}

#[tokio::test]
async fn test_recovery_message_serialization() {
    // Create a recovery message
    let msg = RecoveryMessage::new(100, 0, 1);

    // Serialize
    let data = msg.serialize();
    assert!(!data.is_empty());

    // Deserialize
    let restored = RecoveryMessage::deserialize(&data, 100, 0, 1).unwrap();

    assert_eq!(restored.block_index, 100);
    assert_eq!(restored.view_number, 0);
}

// ============================================================================
// Consensus Payload Tests
// ============================================================================

#[tokio::test]
async fn test_consensus_payload_creation() {
    let payload = ConsensusPayload::new(
        0x4E454F,
        100,
        0,
        0,
        ConsensusMessageType::PrepareRequest,
        vec![0x01, 0x02, 0x03],
    );

    assert_eq!(payload.network, 0x4E454F);
    assert_eq!(payload.block_index, 100);
    assert_eq!(payload.validator_index, 0);
    assert_eq!(payload.view_number, 0);
    assert_eq!(payload.message_type, ConsensusMessageType::PrepareRequest);
    assert_eq!(payload.data, vec![0x01, 0x02, 0x03]);
}

#[tokio::test]
async fn test_consensus_payload_message_bytes() {
    // Verify to_message_bytes produces the correct DBFTPlugin on-wire layout.
    // Sign data for ExtensiblePayload is [network:4][payload_hash:32] computed
    // by ConsensusService::dbft_sign_data — not a field on ConsensusPayload.
    let payload = ConsensusPayload::new(
        0x4E454F,
        100,
        0,
        0,
        ConsensusMessageType::PrepareRequest,
        vec![0x01, 0x02, 0x03],
    );

    let bytes = payload.to_message_bytes();
    assert!(!bytes.is_empty());

    // to_message_bytes should be deterministic
    let bytes2 = payload.to_message_bytes();
    assert_eq!(bytes, bytes2);

    // Layout: [type:1][block_index:4][validator_index:1][view_number:1][body...]
    assert_eq!(bytes[0], ConsensusMessageType::PrepareRequest.to_byte());
    assert_eq!(&bytes[1..5], &100u32.to_le_bytes());
    assert_eq!(bytes[5], 0); // validator_index
    assert_eq!(bytes[6], 0); // view_number
    assert_eq!(&bytes[7..], &[0x01u8, 0x02, 0x03]);
}

// ============================================================================
// Multi-Validator Simulation Tests
// ============================================================================

#[tokio::test]
async fn test_multi_validator_prepare_response_collection() {
    let (mut service, _rx) = create_consensus_service(Some(0), 7);
    service.start(0, 1000, UInt256::zero(), 0).unwrap();

    // Simulate receiving PrepareResponses from other validators
    // For 7 validators, we need m=5 responses to proceed to commit

    // Add responses (simulating context directly for unit test)
    let context = service.context();
    assert_eq!(context.prepare_responses.len(), 0);
}

// ============================================================================
// Edge Case Tests
// ============================================================================

#[tokio::test]
async fn test_consensus_handles_empty_transaction_list() {
    let (mut service, mut rx) = create_consensus_service(Some(0), 7);
    service.start(0, 1000, UInt256::zero(), 0).unwrap();

    // The primary asks for transactions only after the initial timer expires.
    service.on_timer_tick(16_001).unwrap();

    // Drain RequestTransactions
    let _ = rx.recv().await;

    // Send empty transaction list
    let result = service.on_transactions_received(vec![]);
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_consensus_single_validator_network() {
    let (mut service, mut rx) = create_consensus_service(Some(0), 1);
    service.start(0, 1000, UInt256::zero(), 0).unwrap();

    // The single validator still follows the initial primary timer gate.
    service.on_timer_tick(16_001).unwrap();

    // Single validator is always primary
    assert!(service.context().is_primary());

    // Validator count should be 1
    assert_eq!(service.context().validator_count(), 1);

    // Should request transactions
    let event = rx.recv().await.expect("event");
    assert!(matches!(event, ConsensusEvent::RequestTransactions { .. }));
}

#[tokio::test]
async fn test_consensus_message_type_variants() {
    // Verify all message types are distinct
    let types = [
        ConsensusMessageType::ChangeView,
        ConsensusMessageType::PrepareRequest,
        ConsensusMessageType::PrepareResponse,
        ConsensusMessageType::Commit,
        ConsensusMessageType::RecoveryRequest,
        ConsensusMessageType::RecoveryMessage,
    ];

    for (i, t1) in types.iter().enumerate() {
        for (j, t2) in types.iter().enumerate() {
            if i == j {
                assert_eq!(t1, t2);
            } else {
                assert_ne!(t1, t2);
            }
        }
    }
}

// ============================================================================
// R01/R02 Regression Tests (systematic review 2026-09-05)
// ============================================================================

/// R01: the primary's PrepareRequest and a PrepareResponse signed by the
/// primary occupy ONE preparation slot. Before the fix, request + primary
/// response + one backup response reached M with only two distinct voters,
/// letting a malicious primary equivocate backups into different blocks.
#[tokio::test]
async fn r01_primary_request_and_response_share_one_vote_slot() {
    let validators = create_test_validators(4); // M = 3
    let mut ctx = ConsensusContext::new(100, validators, Some(1), None);
    // Block 100, view 0 -> primary is validator 0.
    assert_eq!(ctx.primary_index(), 0);

    ctx.prepare_request_received = true;
    // The countable votes are the responses whose PreparationHash matches the
    // proposal this node knows about; give every response the same hash.
    ctx.preparation_hash = Some(UInt256::zero());
    // The primary's extra response must occupy its existing slot, adding no
    // second vote.
    ctx.add_prepare_response(0, vec![], Some(UInt256::zero()))
        .unwrap();
    assert!(!ctx.has_enough_prepare_responses());

    ctx.add_prepare_response(2, vec![], Some(UInt256::zero()))
        .unwrap();
    // Old counting: request (1) + responses (2) = 3 >= M -> wrongly enough.
    assert!(!ctx.has_enough_prepare_responses());

    ctx.add_prepare_response(3, vec![], Some(UInt256::zero()))
        .unwrap();
    assert!(ctx.has_enough_prepare_responses());
}

/// R01: without a seen PrepareRequest, the primary's response IS its vote.
#[tokio::test]
async fn r01_primary_response_counts_once_without_request() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(1), None);
    ctx.preparation_hash = Some(UInt256::zero());

    ctx.add_prepare_response(0, vec![], Some(UInt256::zero()))
        .unwrap(); // primary's vote
    ctx.add_prepare_response(1, vec![], Some(UInt256::zero()))
        .unwrap();
    assert!(!ctx.has_enough_prepare_responses());

    ctx.add_prepare_response(3, vec![], Some(UInt256::zero()))
        .unwrap();
    assert!(ctx.has_enough_prepare_responses());
}

/// R02: a Commit must never be signed without a verified proposal — both
/// the proposed block hash and the preparation hash must be present.
#[tokio::test]
async fn r02_commit_gate_requires_verified_proposal() {
    let validators = create_test_validators(4);
    let mut ctx = ConsensusContext::new(100, validators, Some(1), None);
    assert!(!ctx.can_sign_commit());

    // A block hash alone (no verified preparation) is not enough.
    ctx.proposed_block_hash = Some(UInt256::zero());
    assert!(!ctx.can_sign_commit());

    // A preparation hash alone (no block hash) is not enough either.
    ctx.proposed_block_hash = None;
    ctx.preparation_hash = Some(UInt256::zero());
    assert!(!ctx.can_sign_commit());

    ctx.proposed_block_hash = Some(UInt256::zero());
    assert!(ctx.can_sign_commit());
}
