use super::helpers::{create_validators_with_keys, sign_commit, sign_payload};
use crate::messages::{
    ChangeViewMessage, CommitMessage, ConsensusPayload, PrepareRequestMessage,
    PrepareResponseMessage,
};
use crate::test_support::create_test_validators;
use crate::{ChangeViewReason, ConsensusMessageType};
use crate::{ConsensusEvent, ConsensusService};
use neo_primitives::UInt256;
use tokio::sync::mpsc;

#[tokio::test]
async fn timer_tick_triggers_change_view_broadcast() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);

    service
        .start(0, 0, UInt256::zero(), 0)
        .expect("consensus service should start");
    service
        .on_timer_tick(crate::context::BLOCK_TIME_MS * 2 + 1)
        .expect("timer tick should succeed");

    let mut change_view = None;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BroadcastMessage(payload) = event
            && payload.message_type == ConsensusMessageType::ChangeView
        {
            change_view = Some(payload);
            break;
        }
    }

    let payload = change_view.expect("change view payload");
    let msg = ChangeViewMessage::deserialize(
        &payload.data,
        payload.block_index,
        payload.view_number,
        payload.validator_index,
    )
    .expect("change view deserialize");
    assert_eq!(msg.reason, ChangeViewReason::Timeout);
    assert_eq!(
        msg.new_view_number().expect("should have new view number"),
        1
    );
}

#[tokio::test]
async fn retried_change_view_preserves_the_first_vote_for_recovery() {
    // Validator 2 asks seats 3, 4 and 5 for recovery. With 3 and 4 offline,
    // the fifth vote must be recoverable from validator 5's reply alone.
    let (validators, keys) = create_validators_with_keys(7);
    let (tx, mut events) = mpsc::channel(16);
    let node = |index: u8| {
        let mut service = ConsensusService::new(
            0x4E454F,
            validators.clone(),
            Some(index),
            keys[usize::from(index)].to_vec(),
            tx.clone(),
        );
        service.start(1, 0, UInt256::zero(), 0).unwrap();
        service
    };
    let mut broadcast = || loop {
        if let ConsensusEvent::BroadcastMessage(payload) = events.try_recv().unwrap() {
            break payload;
        }
    };

    let mut responder = node(5);
    let mut lagging = node(2);
    for time in [1_000, 11_000] {
        responder
            .request_change_view(ChangeViewReason::Timeout, time)
            .unwrap();
        let vote = broadcast();
        assert_eq!(vote.message_type, ConsensusMessageType::ChangeView);
        assert_eq!(
            vote.data,
            ChangeViewMessage::new(1, 0, 5, time, ChangeViewReason::Timeout).serialize()
        );
    }
    for index in [0, 1, 6] {
        node(index)
            .request_change_view(ChangeViewReason::Timeout, 11_100)
            .unwrap();
        responder.process_message(broadcast()).unwrap();
    }
    assert_eq!(responder.context().view_number, 0);
    lagging
        .request_change_view(ChangeViewReason::Timeout, 11_200)
        .unwrap();
    responder.process_message(broadcast()).unwrap();
    assert_eq!(responder.context().view_number, 1);
    assert_eq!(responder.context().last_change_views[&5].timestamp, 1_000);

    lagging.request_recovery().unwrap();
    responder.process_message(broadcast()).unwrap();
    let recovery = broadcast();
    assert_eq!(recovery.message_type, ConsensusMessageType::RecoveryMessage);
    lagging.process_message(recovery).unwrap();
    assert_eq!(lagging.context().view_number, 1);
}

#[tokio::test]
async fn view_change_rotates_primary_by_view() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let validators = create_test_validators(7);
    let mut service = ConsensusService::new(network, validators, Some(0), vec![], tx);

    service
        .start(10, 0, UInt256::zero(), 0)
        .expect("consensus service should start");
    assert_eq!(service.context().primary_index(), 3);

    service
        .context
        .reset_for_new_view(1, crate::context::BLOCK_TIME_MS * 2 + 1);
    assert_eq!(service.context().primary_index(), 2);

    service
        .context
        .reset_for_new_view(2, crate::context::BLOCK_TIME_MS * 2 + 2);
    assert_eq!(service.context().primary_index(), 1);
}

#[tokio::test]
async fn timeout_view_change_allows_new_prepare_request() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);

    service
        .start(0, 0, UInt256::zero(), 0)
        .expect("consensus service should start");
    while rx.try_recv().is_ok() {}

    service
        .on_timer_tick(crate::context::BLOCK_TIME_MS * 2 + 1)
        .expect("timer tick should succeed");

    let mut change_view = None;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BroadcastMessage(payload) = event
            && payload.message_type == ConsensusMessageType::ChangeView
        {
            change_view = Some(payload);
            break;
        }
    }

    let change_view = change_view.expect("change view payload");
    let change_view_msg = ChangeViewMessage::deserialize(
        &change_view.data,
        change_view.block_index,
        change_view.view_number,
        change_view.validator_index,
    )
    .expect("change view message");
    let new_view = change_view_msg
        .new_view_number()
        .expect("should have new view number");

    let validator_count = service.context.validator_count() as i64;
    let new_primary =
        (service.context.block_index as i64 - new_view as i64).rem_euclid(validator_count) as u8;
    service.context.my_index = Some(new_primary);
    service
        .context
        .reset_for_new_view(new_view, change_view_msg.timestamp);
    let new_deadline = service.context().view_start_time + service.context().get_timeout();
    service
        .on_timer_tick(new_deadline + 1)
        .expect("timer tick should succeed");
    while rx.try_recv().is_ok() {}

    let tx_hashes = vec![UInt256::from([0x33; 32])];
    service
        .on_transactions_received(tx_hashes.clone())
        .expect("should process transactions");

    let mut prepare_payload = None;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BroadcastMessage(payload) = event
            && payload.message_type == ConsensusMessageType::PrepareRequest
        {
            prepare_payload = Some(payload);
            break;
        }
    }

    let prepare_payload = prepare_payload.expect("prepare request");
    let prepare_msg = PrepareRequestMessage::deserialize_body(
        &prepare_payload.data,
        prepare_payload.block_index,
        prepare_payload.view_number,
        prepare_payload.validator_index,
    )
    .expect("prepare request msg");
    assert_eq!(prepare_msg.view_number, new_view);
    assert_eq!(prepare_msg.transaction_hashes, tx_hashes);
}

#[tokio::test]
async fn view_change_allows_consensus_to_complete() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(3), keys[3].to_vec(), tx);

    service
        .start(0, 1_000, UInt256::zero(), 0)
        .expect("consensus service should start");
    while rx.try_recv().is_ok() {}

    for validator_index in 0..=2 {
        let msg = ChangeViewMessage::new(
            0,
            0,
            validator_index,
            2_000 + validator_index as u64,
            ChangeViewReason::Timeout,
        );
        let mut payload = ConsensusPayload::new(
            network,
            0,
            validator_index,
            0,
            ConsensusMessageType::ChangeView,
            msg.serialize(),
        );
        sign_payload(&service, &mut payload, &keys[validator_index as usize]);
        service
            .process_message(payload)
            .expect("should process message");
    }

    let mut requested = false;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::RequestTransactions { block_index, .. } = event {
            requested = block_index == 0;
            break;
        }
    }

    assert!(!requested);
    assert_eq!(service.context().view_number, 1);
    assert!(service.context().is_primary());
    let new_deadline = service.context().view_start_time + service.context().get_timeout();
    service
        .on_timer_tick(new_deadline + 1)
        .expect("timer tick should succeed");

    let tx_hashes = vec![UInt256::from([0x44; 32])];
    service
        .on_transactions_received(tx_hashes.clone())
        .expect("should process transactions");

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
    let prep_hash = service
        .context()
        .preparation_hash
        .expect("preparation hash");

    for validator_index in 0..=1 {
        let response = PrepareResponseMessage::new(0, 1, validator_index, prep_hash);
        let mut payload = ConsensusPayload::new(
            network,
            0,
            validator_index,
            1,
            ConsensusMessageType::PrepareResponse,
            response.serialize(),
        );
        sign_payload(&service, &mut payload, &keys[validator_index as usize]);
        service
            .process_message(payload)
            .expect("should process message");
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
    assert_eq!(commit_payload.validator_index, 3);
    assert_eq!(commit_payload.view_number, 1);
    assert_eq!(commit_payload.block_index, prepare_payload.block_index);
    let permit = commit_payload
        .commit_persistence
        .as_ref()
        .expect("local Commit must carry a persistence permit");
    assert!(permit.validate().is_ok());
    assert!(permit.covers_commit(
        commit_payload.block_index,
        commit_payload.view_number,
        commit_payload.validator_index,
        &commit_payload.data,
    ));

    let block_hash = service.context().proposed_block_hash.expect("block hash");

    for validator_index in 0..=1 {
        let signature = sign_commit(network, &block_hash, &keys[validator_index as usize]);
        let commit = CommitMessage::new(0, 1, validator_index, signature.clone());
        let mut payload = ConsensusPayload::new(
            network,
            0,
            validator_index,
            1,
            ConsensusMessageType::Commit,
            commit.serialize(),
        );
        sign_payload(&service, &mut payload, &keys[validator_index as usize]);
        service
            .process_message(payload)
            .expect("should process message");
    }

    let mut committed = None;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BlockCommitted { block_index, .. } = event {
            committed = Some(block_index);
            break;
        }
    }

    assert_eq!(committed, Some(0));
}

#[tokio::test]
async fn change_view_threshold_triggers_view_change() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service
        .start(0, 1_000, UInt256::zero(), 0)
        .expect("consensus service should start");

    for validator_index in 1..=3 {
        let msg = ChangeViewMessage::new(
            0,
            0,
            validator_index,
            1_000 + validator_index as u64,
            ChangeViewReason::Timeout,
        );
        let mut payload = ConsensusPayload::new(
            network,
            0,
            validator_index,
            0,
            ConsensusMessageType::ChangeView,
            msg.serialize(),
        );
        sign_payload(&service, &mut payload, &keys[validator_index as usize]);
        service
            .process_message(payload)
            .expect("should process message");
    }

    let mut view_changed = None;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::ViewChanged {
            old_view, new_view, ..
        } = event
        {
            view_changed = Some((old_view, new_view));
            break;
        }
    }

    assert_eq!(view_changed, Some((0, 1)));
    assert_eq!(service.context().view_number, 1);
    // The remote ChangeView timestamps above are tiny test values. The local
    // timer/view start must use the local wall clock instead.
    assert!(service.context().view_start_time > 1_000_000_000);
    assert_ne!(service.context().view_start_time, 1_001);
    assert_eq!(
        service.context().get_timeout(),
        crate::context::BLOCK_TIME_MS * 4
    );
}

#[tokio::test]
async fn recovery_request_when_more_than_f_committed() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service
        .start(0, 1_000, UInt256::zero(), 0)
        .expect("consensus service should start");
    while rx.try_recv().is_ok() {}

    // Simulate 2 nodes committed (F=1 for 4 validators, so 2 > F)
    let block_hash = UInt256::from([0x55; 32]);
    service.context.proposed_block_hash = Some(block_hash);
    for validator_index in 1..=2 {
        let signature = sign_commit(network, &block_hash, &keys[validator_index as usize]);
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
        service
            .process_message(payload)
            .expect("should process message");
    }

    service
        .request_change_view(ChangeViewReason::Timeout, 2_000)
        .expect("should request change view");

    let mut recovery_sent = false;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BroadcastMessage(payload) = event
            && payload.message_type == ConsensusMessageType::RecoveryRequest
        {
            recovery_sent = true;
            break;
        }
    }

    assert!(recovery_sent);
    // The timer starts from the local clock, never the caller's timestamp.
    assert!(service.context().view_start_time > 1_000_000_000);
    assert_ne!(service.context().view_start_time, 2_000);
    assert_eq!(
        service.context().get_timeout(),
        crate::context::BLOCK_TIME_MS * 4
    );
}

#[tokio::test]
async fn stale_change_view_only_sends_one_recovery_response() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(2), keys[2].to_vec(), tx);

    service
        .start(0, 1_000, UInt256::zero(), 0)
        .expect("consensus service should start");
    service.context.reset_for_new_view(1, 2_000);
    let message = ChangeViewMessage::new(0, 0, 1, 1_500, ChangeViewReason::Timeout);
    let mut payload = ConsensusPayload::new(
        network,
        0,
        1,
        0,
        ConsensusMessageType::ChangeView,
        message.serialize(),
    );
    sign_payload(&service, &mut payload, &keys[1]);

    service
        .process_message(payload.clone())
        .expect("should process message");
    service
        .process_message(payload)
        .expect("should process message");

    let recovery_count = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|event| matches!(event, ConsensusEvent::BroadcastMessage(payload) if payload.message_type == ConsensusMessageType::RecoveryMessage))
        .count();
    assert_eq!(recovery_count, 1);
    assert!(service.context().change_views.is_empty());
    assert!(service.context().last_change_view_timestamps.is_empty());
    assert!(service.context().change_view_invocations.is_empty());
}

#[tokio::test]
async fn no_view_change_after_commit_sent() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service
        .start(0, 1_000, UInt256::zero(), 0)
        .expect("consensus service should start");

    let block_hash = UInt256::from([0x66; 32]);
    service.context.proposed_block_hash = Some(block_hash);
    let signature = sign_commit(network, &block_hash, &keys[0]);
    service.context.commits.insert(0, signature);

    let msg = ChangeViewMessage::new(0, 0, 1, 2_000, ChangeViewReason::Timeout);
    let mut payload = ConsensusPayload::new(
        network,
        0,
        1,
        0,
        ConsensusMessageType::ChangeView,
        msg.serialize(),
    );
    sign_payload(&service, &mut payload, &keys[1]);

    service
        .process_message(payload)
        .expect("should process message");

    assert_eq!(service.context.view_number, 0);
    assert!(service.context.change_views.is_empty());
}

#[tokio::test]
async fn m_minus_one_change_views_not_enough() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service
        .start(0, 1_000, UInt256::zero(), 0)
        .expect("consensus service should start");

    // M = 4 - 1 = 3, send only 2 ChangeView messages (M-1)
    for validator_index in 1..=2 {
        let msg = ChangeViewMessage::new(
            0,
            0,
            validator_index,
            1_000 + validator_index as u64,
            ChangeViewReason::Timeout,
        );
        let mut payload = ConsensusPayload::new(
            network,
            0,
            validator_index,
            0,
            ConsensusMessageType::ChangeView,
            msg.serialize(),
        );
        sign_payload(&service, &mut payload, &keys[validator_index as usize]);
        service
            .process_message(payload)
            .expect("should process message");
    }

    assert_eq!(service.context.view_number, 0);
    assert_eq!(service.context.change_views.len(), 2);
}

#[tokio::test]
async fn multi_view_jump_emits_change_agreement_for_target_view() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(5, 1_000, UInt256::zero(), 0).unwrap();

    // M = 3 validators send ChangeView jumping directly to new_view = 3 (original_view = 2).
    for idx in 1..=3u8 {
        let msg =
            ChangeViewMessage::new(5, 2, idx, 2_000 + u64::from(idx), ChangeViewReason::Timeout);
        let mut payload = ConsensusPayload::new(
            network,
            5,
            idx,
            2,
            ConsensusMessageType::ChangeView,
            msg.serialize(),
        );
        sign_payload(&service, &mut payload, &keys[idx as usize]);
        service.process_message(payload).unwrap();
    }

    assert_eq!(service.context().view_number, 3);
    let mut saw_agreement = false;
    while let Ok(ev) = rx.try_recv() {
        if let ConsensusEvent::BroadcastMessage(payload) = ev
            && payload.message_type == ConsensusMessageType::ChangeView
        {
            let cv = ChangeViewMessage::deserialize(
                &payload.data,
                payload.block_index,
                payload.view_number,
                payload.validator_index,
            )
            .expect("valid ChangeView");
            if cv.reason == ChangeViewReason::ChangeAgreement {
                assert_eq!(payload.view_number, 2);
                assert_eq!(cv.new_view_number().expect("new view"), 3);
                saw_agreement = true;
            }
        }
    }
    assert!(saw_agreement, "expected ChangeAgreement targeting view 3");
}

#[tokio::test]
async fn off_view_commit_reaches_on_commit_and_triggers_recovery() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(5, 1_000, UInt256::zero(), 0).unwrap();
    service.context.reset_for_new_view(2, 2_000);

    // Off-view Commit from view 0 must still be recorded as recovery evidence.
    let block_hash = UInt256::from([0x22; 32]);
    let sig = sign_commit(network, &block_hash, &keys[1]);
    let commit = CommitMessage::new(5, 0, 1, sig);
    let mut payload = ConsensusPayload::new(
        network,
        5,
        1,
        0,
        ConsensusMessageType::Commit,
        commit.serialize(),
    );
    sign_payload(&service, &mut payload, &keys[1]);

    service.process_message(payload).unwrap();
    assert!(service.context().commits.contains_key(&1));
    assert_eq!(
        service.context().commit_view_numbers.get(&1).copied(),
        Some(0)
    );
}

#[tokio::test]
async fn tx_invalid_change_view_broadcasts_rejected_hashes_without_compact_invocation() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);
    service.start(5, 1_000, UInt256::zero(), 0).unwrap();

    let rejected_hash = UInt256::from([0x77; 32]);
    service.record_rejected_transaction(rejected_hash);
    service
        .request_change_view(ChangeViewReason::TxInvalid, 2_000)
        .expect("request change view");

    assert!(
        !service.context().change_view_invocations.contains_key(&1),
        "ChangeView with rejected_hashes must not cache compact recovery invocation"
    );

    let cv_payload = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|ev| match ev {
            ConsensusEvent::BroadcastMessage(payload)
                if payload.message_type == ConsensusMessageType::ChangeView =>
            {
                Some(payload)
            }
            _ => None,
        })
        .expect("ChangeView broadcast");
    let parsed = ChangeViewMessage::deserialize(
        &cv_payload.data,
        cv_payload.block_index,
        cv_payload.view_number,
        cv_payload.validator_index,
    )
    .expect("deserialize ChangeView");
    assert_eq!(parsed.reason, ChangeViewReason::TxInvalid);
    assert_eq!(parsed.rejected_hashes, vec![rejected_hash]);

    // A retry without hashes cannot supply a compact witness for the first vote.
    service
        .request_change_view(ChangeViewReason::Timeout, 3_000)
        .unwrap();
    assert_eq!(service.context().last_change_view_timestamps[&1], 2_000);
    assert!(!service.context().change_view_invocations.contains_key(&1));
}

#[tokio::test]
async fn send_change_view_broadcast_failure_leaves_local_state_unchanged() {
    let network = 0x4E454F;
    let (tx, rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);
    service.start(5, 1_000, UInt256::zero(), 0).unwrap();

    // Dropping the receiver simulates a transport/broadcast failure.
    drop(rx);

    let err = service
        .request_change_view(ChangeViewReason::Timeout, 2_000)
        .expect_err("closed event channel must fail broadcast");
    assert!(!err.to_string().is_empty());

    assert!(service.context().change_views.is_empty());
    assert!(service.context().last_change_view_timestamps.is_empty());
    assert!(service.context().change_view_invocations.is_empty());
}

#[tokio::test]
async fn request_change_view_at_view_255_requests_recovery() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);
    service.start(5, 1_000, UInt256::zero(), 0).unwrap();
    service.context.reset_for_new_view(u8::MAX, 2_000);
    service.context.change_timer(1, 1);

    service
        .request_change_view(ChangeViewReason::Timeout, 3_000)
        .expect("view 255 must fall back to recovery instead of overflowing");

    assert_eq!(
        service.context().get_timeout(),
        service
            .context()
            .effective_block_time()
            .saturating_mul(1u64 << 20),
        "view 255 recovery fallback must reschedule timer with 20-bit clamped backoff"
    );

    let broadcast = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|ev| match ev {
            ConsensusEvent::BroadcastMessage(payload) => Some(payload),
            _ => None,
        })
        .expect("broadcast message");
    assert_eq!(
        broadcast.message_type,
        ConsensusMessageType::RecoveryRequest
    );
}

#[tokio::test]
async fn pre_prepare_request_pending_commit_survives_change_view() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);
    service.start(5, 1_000, UInt256::zero(), 0).unwrap();

    // Validator 2 commits on view 0 BEFORE PrepareRequest has arrived (`proposed_block_hash == None`).
    let block_hash = UInt256::from([0x22; 32]);
    let sig = sign_commit(network, &block_hash, &keys[2]);
    let commit = CommitMessage::new(5, 0, 2, sig.clone());
    let mut commit_payload = ConsensusPayload::new(
        network,
        5,
        2,
        0,
        ConsensusMessageType::Commit,
        commit.serialize(),
    );
    sign_payload(&service, &mut commit_payload, &keys[2]);

    service.process_message(commit_payload).unwrap();
    assert!(service.pending_commits.contains_key(&2));
    assert!(service.context().pending_commit_validators.contains(&2));
    let timeout_after_pending = service.context().get_timeout();
    assert!(
        timeout_after_pending >= service.context().effective_block_time(),
        "buffering pre-PrepareRequest commit must extend the view timer"
    );

    // 3 change views drive view 0 -> view 1 (`m = 3` for 4 validators).
    for validator_idx in [0u8, 1u8, 3u8] {
        let cv = ChangeViewMessage::new(5, 0, validator_idx, 1, ChangeViewReason::Timeout);
        let mut cv_payload = ConsensusPayload::new(
            network,
            5,
            validator_idx,
            0,
            ConsensusMessageType::ChangeView,
            cv.serialize(),
        );
        sign_payload(&service, &mut cv_payload, &keys[validator_idx as usize]);
        service.process_message(cv_payload).unwrap();
    }

    assert_eq!(service.context().view_number, 1);
    assert!(service.pending_commits.is_empty());
    assert!(
        service.context().commits.contains_key(&2),
        "pending commit from view 0 must migrate into context.commits across change_view"
    );
    assert_eq!(
        service.context().commit_view_numbers.get(&2).copied(),
        Some(0),
        "migrated commit must retain its original view number"
    );
    assert_eq!(service.context().count_committed(), 1);
    assert!(!service.context().has_enough_commits());

    // A duplicate commit from validator 2 in the new view must still be rejected.
    let dup_sig = sign_commit(network, &block_hash, &keys[2]);
    let dup_commit = CommitMessage::new(5, 1, 2, dup_sig);
    let mut dup_payload = ConsensusPayload::new(
        network,
        5,
        2,
        1,
        ConsensusMessageType::Commit,
        dup_commit.serialize(),
    );
    sign_payload(&service, &mut dup_payload, &keys[2]);
    assert!(matches!(
        service.process_message(dup_payload),
        Err(crate::ConsensusError::AlreadyReceived(2))
    ));

    // Once this node commits in view 1, RecoveryMessage must include validator 2's migrated commit.
    let my_sig = sign_commit(network, &block_hash, &keys[1]);
    service.context.add_commit(1, 1, my_sig).unwrap();
    service
        .context
        .commit_invocations
        .insert(1, vec![0x0C, 0x40]);
    let recovery = service.build_recovery_message().unwrap();
    let recovered_commit = recovery
        .commit_messages
        .iter()
        .find(|entry| entry.validator_index == 2)
        .expect("migrated commit must appear in RecoveryMessage");
    assert_eq!(recovered_commit.view_number, 0);
    assert_eq!(recovered_commit.signature, sig);
}
