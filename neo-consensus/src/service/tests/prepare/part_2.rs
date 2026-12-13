#![allow(dead_code, unused_imports)]

use super::super::super::helpers::{
    compute_header_hash, compute_merkle_root, compute_next_consensus_address,
};
use super::super::helpers::{create_validators_with_keys, sign_commit, sign_payload};
use super::super::*;
use super::*;
use crate::messages::{
    CommitMessage, ConsensusPayload, PrepareRequestMessage, PrepareResponseMessage,
};
use crate::{ConsensusError, ConsensusMessageType};
use crate::{ConsensusEvent, ConsensusService};
use neo_cryptography::MerkleTree;
use neo_primitives::UInt256;
use tokio::sync::mpsc;

#[tokio::test]
async fn prepare_responses_trigger_commit_broadcast() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();
    while rx.try_recv().is_ok() {}
    fire_initial_primary_timer(&mut service);

    service.on_transactions_received(Vec::new()).unwrap();

    let prepare_payload = loop {
        match rx.try_recv() {
            Ok(ConsensusEvent::BroadcastMessage(payload))
                if payload.message_type == ConsensusMessageType::PrepareRequest =>
            {
                break payload;
            }
            Ok(_) => continue,
            Err(_) => continue,
        }
    };

    let preparation_hash = service
        .context()
        .preparation_hash
        .expect("preparation hash");

    for validator_index in 1..=2 {
        let response = PrepareResponseMessage::new(0, 0, validator_index, preparation_hash);
        let mut payload = ConsensusPayload::new(
            network,
            0,
            validator_index,
            0,
            ConsensusMessageType::PrepareResponse,
            response.serialize(),
        );
        sign_payload(&service, &mut payload, &keys[validator_index as usize]);
        service.process_message(payload).unwrap();
    }

    let mut commit_payload = None;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BroadcastMessage(payload) = event
            && payload.message_type == ConsensusMessageType::Commit
        {
            commit_payload = Some(payload);
            break;
        }
    }

    let commit_payload = commit_payload.expect("commit payload");
    assert_eq!(commit_payload.validator_index, 0);
    assert_eq!(commit_payload.block_index, 0);
    assert_eq!(commit_payload.view_number, 0);
    assert_eq!(commit_payload.data.len(), 64);
    assert_eq!(commit_payload.block_index, prepare_payload.block_index);
}

#[tokio::test]
async fn commits_reach_threshold_emit_block_committed() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();
    fire_initial_primary_timer(&mut service);
    service.on_transactions_received(Vec::new()).unwrap();

    let mut prepare_payload = None;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BroadcastMessage(payload) = event
            && payload.message_type == ConsensusMessageType::PrepareRequest
        {
            prepare_payload = Some(payload);
            break;
        }
    }
    let prepare_payload = prepare_payload.expect("prepare request payload");

    let preparation_hash = service
        .context()
        .preparation_hash
        .expect("preparation hash");

    for validator_index in 1..=2 {
        let response = PrepareResponseMessage::new(0, 0, validator_index, preparation_hash);
        let mut payload = ConsensusPayload::new(
            network,
            0,
            validator_index,
            0,
            ConsensusMessageType::PrepareResponse,
            response.serialize(),
        );
        sign_payload(&service, &mut payload, &keys[validator_index as usize]);
        service.process_message(payload).unwrap();
    }

    // Sending our Commit starts the C# recovery window at one block interval (T).
    assert_eq!(
        service.context().get_timeout(),
        service.context().expected_block_time
    );

    let block_hash = service.context().proposed_block_hash.expect("block hash");

    for validator_index in 1..=2 {
        let signature = sign_commit(network, &block_hash, &keys[validator_index as usize]);
        let commit = CommitMessage::new(0, 0, validator_index, signature.clone());
        let mut payload = ConsensusPayload::new(
            network,
            0,
            validator_index,
            0,
            ConsensusMessageType::Commit,
            commit.serialize(),
        );
        sign_payload(&service, &mut payload, &keys[validator_index as usize]);
        service.process_message(payload).unwrap();
    }

    let mut committed = None;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BlockCommitted { block_index, .. } = event {
            committed = Some(block_index);
            break;
        }
    }

    assert_eq!(committed, Some(0));
    assert_eq!(prepare_payload.block_index, 0);
}

#[tokio::test]
async fn recovered_primary_confirms_transactions_and_emits_commit() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(0, 1_000, UInt256::zero(), 0).unwrap();

    // Simulate recovery state for primary validator 0: PrepareRequest was already sent,
    // two backup PrepareResponses are already recorded (M=3 -> M-1=2), and transactions
    // are not yet marked available locally.
    let tx_hash = UInt256::from([0x55; 32]);
    let prep_hash = UInt256::from([0x66; 32]);
    let block_hash = UInt256::from([0x77; 32]);
    service.context.prepare_request_received = true;
    service.context.transactions_available = false;
    service.context.proposed_tx_hashes = vec![tx_hash];
    service.context.preparation_hash = Some(prep_hash);
    service.context.proposed_block_hash = Some(block_hash);
    service
        .context
        .add_prepare_response(1, vec![0x01], Some(prep_hash))
        .unwrap();
    service
        .context
        .add_prepare_response(2, vec![0x02], Some(prep_hash))
        .unwrap();

    service.on_transactions_received(vec![tx_hash]).unwrap();

    assert!(service.context().transactions_available);
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let commits = events
        .iter()
        .filter(|ev| {
            matches!(
                ev,
                ConsensusEvent::BroadcastMessage(p)
                    if p.message_type == ConsensusMessageType::Commit
            )
        })
        .count();
    let prepare_reqs = events
        .iter()
        .filter(|ev| {
            matches!(
                ev,
                ConsensusEvent::BroadcastMessage(p)
                    if p.message_type == ConsensusMessageType::PrepareRequest
            )
        })
        .count();
    let prepare_resps = events
        .iter()
        .filter(|ev| {
            matches!(
                ev,
                ConsensusEvent::BroadcastMessage(p)
                    if p.message_type == ConsensusMessageType::PrepareResponse
            )
        })
        .count();
    assert_eq!(
        commits, 1,
        "recovered primary must commit once quorum is met"
    );
    assert_eq!(prepare_reqs, 0, "must not re-broadcast PrepareRequest");
    assert_eq!(prepare_resps, 0, "primary must not emit PrepareResponse");
}

#[tokio::test]
async fn set_next_consensus_flows_into_proposed_block_hash_and_committed_block_data() {
    let network = 0x4E454F;
    let custom_next_consensus = neo_primitives::UInt160::from([0x99; 20]);

    // Baseline service without override uses current validator BFT address.
    let (tx_base, _rx_base) = mpsc::channel(100);
    let (validators_base, keys_base) = create_validators_with_keys(4);
    let mut base_service = ConsensusService::new(
        network,
        validators_base,
        Some(0),
        keys_base[0].to_vec(),
        tx_base,
    );
    base_service.start(0, 1_000, UInt256::zero(), 0).unwrap();
    fire_initial_primary_timer(&mut base_service);
    base_service.on_transactions_received(Vec::new()).unwrap();
    let base_block_hash = base_service
        .context()
        .proposed_block_hash
        .expect("baseline block hash");

    // Primary with explicit rotated next_consensus computes a distinct block hash and
    // propagates next_consensus into BlockCommitted.
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(0, 1_000, UInt256::zero(), 0).unwrap();
    service.set_next_consensus(custom_next_consensus);
    fire_initial_primary_timer(&mut service);
    service.on_transactions_received(Vec::new()).unwrap();

    let rotated_block_hash = service
        .context()
        .proposed_block_hash
        .expect("rotated block hash");
    assert_ne!(
        rotated_block_hash, base_block_hash,
        "distinct next_consensus must change header hash"
    );
    let preparation_hash = service
        .context()
        .preparation_hash
        .expect("preparation hash");

    for validator_index in 1..=2 {
        let response = PrepareResponseMessage::new(0, 0, validator_index, preparation_hash);
        let mut payload = ConsensusPayload::new(
            network,
            0,
            validator_index,
            0,
            ConsensusMessageType::PrepareResponse,
            response.serialize(),
        );
        sign_payload(&service, &mut payload, &keys[validator_index as usize]);
        service.process_message(payload).unwrap();
    }

    for validator_index in 1..=2 {
        let signature = sign_commit(
            network,
            &rotated_block_hash,
            &keys[validator_index as usize],
        );
        let commit = CommitMessage::new(0, 0, validator_index, signature);
        let mut payload = ConsensusPayload::new(
            network,
            0,
            validator_index,
            0,
            ConsensusMessageType::Commit,
            commit.serialize(),
        );
        sign_payload(&service, &mut payload, &keys[validator_index as usize]);
        service.process_message(payload).unwrap();
    }

    let mut committed_next_consensus = None;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BlockCommitted { block_data, .. } = event {
            committed_next_consensus = Some(block_data.next_consensus);
            break;
        }
    }
    assert_eq!(committed_next_consensus, Some(custom_next_consensus));
}

#[tokio::test]
async fn primary_prepare_response_ignored_unconditionally_and_send_prepare_response_extends_timer()
{
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    // Node 1 is backup at block 0, view 0 (primary is 0). Use wall-clock start time
    // so `extend_timer_by_factor`'s `current_timestamp()` elapsed check stays active.
    let now = crate::service::helpers::current_timestamp();
    let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);
    service.start(0, now, UInt256::zero(), 0).unwrap();

    // Before PrepareRequest arrives, a PrepareResponse signed by primary (0) is ignored.
    let early_primary_resp = PrepareResponseMessage::new(0, 0, 0, UInt256::from([0x11; 32]));
    let mut early_payload = ConsensusPayload::new(
        network,
        0,
        0,
        0,
        ConsensusMessageType::PrepareResponse,
        early_primary_resp.serialize(),
    );
    sign_payload(&service, &mut early_payload, &keys[0]);
    service.process_message(early_payload).unwrap();
    assert!(!service.context().prepare_responses.contains_key(&0));

    // Receiving an empty-tx PrepareRequest extends once on accept (2T/M) and again in
    // send_prepare_response (2T/M) -> total ~ base_timeout (2T) + 4T/M.
    let base_timeout = service.context().get_timeout();
    let mut prep_req = ConsensusPayload::new(
        network,
        0,
        0,
        0,
        ConsensusMessageType::PrepareRequest,
        PrepareRequestMessage::new(0, 0, 0, 0, UInt256::zero(), now + 1, 42, Vec::new())
            .serialize(),
    );
    sign_payload(&service, &mut prep_req, &keys[0]);
    service.process_message(prep_req).unwrap();
    let two_extensions =
        service.context().effective_block_time().saturating_mul(4) / service.context().m() as u64;
    let one_extension =
        service.context().effective_block_time().saturating_mul(2) / service.context().m() as u64;
    assert!(
        service.context().get_timeout() >= base_timeout + one_extension + one_extension / 2
            && service.context().get_timeout() <= base_timeout + two_extensions + 100,
        "expected timeout extended by PrepareRequest + send_prepare_response (~{}), got {}",
        base_timeout + two_extensions,
        service.context().get_timeout()
    );

    let sent_resp = std::iter::from_fn(|| rx.try_recv().ok()).any(|ev| {
        matches!(
            ev,
            ConsensusEvent::BroadcastMessage(p)
                if p.message_type == ConsensusMessageType::PrepareResponse
        )
    });
    assert!(sent_resp);
}

#[tokio::test]
async fn prepare_request_nonzero_version_requests_block_rejected_by_policy_change_view() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);
    service.start(0, 1_000, UInt256::zero(), 0).unwrap();

    let mut bad_version_req = ConsensusPayload::new(
        network,
        0,
        0,
        0,
        ConsensusMessageType::PrepareRequest,
        PrepareRequestMessage::new(0, 0, 0, 1, UInt256::zero(), 2_000, 1, Vec::new()).serialize(),
    );
    sign_payload(&service, &mut bad_version_req, &keys[0]);
    service.process_message(bad_version_req).unwrap();

    let change_view_reason = std::iter::from_fn(|| rx.try_recv().ok()).find_map(|ev| {
        if let ConsensusEvent::BroadcastMessage(p) = ev
            && p.message_type == ConsensusMessageType::ChangeView
        {
            crate::messages::ChangeViewMessage::deserialize(
                &p.data,
                p.block_index,
                p.view_number,
                p.validator_index,
            )
            .ok()
            .map(|m| m.reason)
        } else {
            None
        }
    });
    assert_eq!(
        change_view_reason,
        Some(crate::ChangeViewReason::BlockRejectedByPolicy)
    );
}

#[tokio::test]
async fn prepare_request_policy_rejections_emit_block_rejected_by_policy_change_view() {
    let network = 0x4E454F;
    let (validators, keys) = create_validators_with_keys(4);
    let expected_prev_hash = UInt256::from([0x11; 32]);
    let prev_timestamp = 1_000_000;

    // 1. prev_hash mismatch -> ChangeView(BlockRejectedByPolicy)
    {
        let (tx, mut rx) = mpsc::channel(100);
        let mut service =
            ConsensusService::new(network, validators.clone(), Some(1), keys[1].to_vec(), tx);
        service
            .start(4, prev_timestamp + 5_000, expected_prev_hash, 0)
            .unwrap();
        service.context.prev_timestamp = prev_timestamp;
        let mut req = ConsensusPayload::new(
            network,
            4,
            0,
            0,
            ConsensusMessageType::PrepareRequest,
            PrepareRequestMessage::new(
                4,
                0,
                0,
                0,
                UInt256::from([0x22; 32]),
                prev_timestamp + 6_000,
                1,
                Vec::new(),
            )
            .serialize(),
        );
        sign_payload(&service, &mut req, &keys[0]);
        service.process_message(req).unwrap();
        assert_eq!(
            broadcast_change_view_reason(&mut rx),
            Some(crate::ChangeViewReason::BlockRejectedByPolicy)
        );
    }

    // 2. Exceeding MaxTransactionsPerBlock -> ChangeView(BlockRejectedByPolicy)
    {
        let (tx, mut rx) = mpsc::channel(100);
        let mut service =
            ConsensusService::new(network, validators.clone(), Some(1), keys[1].to_vec(), tx);
        service
            .start(4, prev_timestamp + 5_000, expected_prev_hash, 0)
            .unwrap();
        service.context.prev_timestamp = prev_timestamp;
        service.context.max_transactions_per_block = 1;
        let mut req = ConsensusPayload::new(
            network,
            4,
            0,
            0,
            ConsensusMessageType::PrepareRequest,
            PrepareRequestMessage::new(
                4,
                0,
                0,
                0,
                expected_prev_hash,
                prev_timestamp + 6_000,
                1,
                vec![UInt256::from([0x33; 32]), UInt256::from([0x44; 32])],
            )
            .serialize(),
        );
        sign_payload(&service, &mut req, &keys[0]);
        service.process_message(req).unwrap();
        assert_eq!(
            broadcast_change_view_reason(&mut rx),
            Some(crate::ChangeViewReason::BlockRejectedByPolicy)
        );
    }

    // 3. Timestamp <= prev_timestamp -> ChangeView(BlockRejectedByPolicy)
    {
        let (tx, mut rx) = mpsc::channel(100);
        let mut service =
            ConsensusService::new(network, validators.clone(), Some(1), keys[1].to_vec(), tx);
        service
            .start(4, prev_timestamp + 5_000, expected_prev_hash, 0)
            .unwrap();
        service.context.prev_timestamp = prev_timestamp;
        let mut req = ConsensusPayload::new(
            network,
            4,
            0,
            0,
            ConsensusMessageType::PrepareRequest,
            PrepareRequestMessage::new(
                4,
                0,
                0,
                0,
                expected_prev_hash,
                prev_timestamp,
                1,
                Vec::new(),
            )
            .serialize(),
        );
        sign_payload(&service, &mut req, &keys[0]);
        service.process_message(req).unwrap();
        assert_eq!(
            broadcast_change_view_reason(&mut rx),
            Some(crate::ChangeViewReason::BlockRejectedByPolicy)
        );
    }

    // 4. Timestamp > now + 8 * TimePerBlock -> ChangeView(BlockRejectedByPolicy)
    {
        let (tx, mut rx) = mpsc::channel(100);
        let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);
        service
            .start(4, prev_timestamp + 5_000, expected_prev_hash, 0)
            .unwrap();
        service.context.prev_timestamp = prev_timestamp;
        let now_ms = crate::service::helpers::current_timestamp();
        let too_far = now_ms
            + service
                .context()
                .effective_block_time()
                .saturating_mul(crate::context::MAX_PREPARE_REQUEST_FUTURE_MS_FACTOR + 2);
        let mut req = ConsensusPayload::new(
            network,
            4,
            0,
            0,
            ConsensusMessageType::PrepareRequest,
            PrepareRequestMessage::new(4, 0, 0, 0, expected_prev_hash, too_far, 1, Vec::new())
                .serialize(),
        );
        sign_payload(&service, &mut req, &keys[0]);
        service.process_message(req).unwrap();
        assert_eq!(
            broadcast_change_view_reason(&mut rx),
            Some(crate::ChangeViewReason::BlockRejectedByPolicy)
        );
    }
}
