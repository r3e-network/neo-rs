#![allow(unused_imports)]

use super::super::super::helpers::{
    compute_header_hash, compute_merkle_root, compute_next_consensus_address,
};
use super::super::helpers::{create_validators_with_keys, sign_commit, sign_payload};
use super::*;
use crate::ConsensusMessageType;
use crate::messages::{
    ChangeViewMessage, ChangeViewPayloadCompact, CommitMessage, CommitPayloadCompact,
    ConsensusPayload, PreparationPayloadCompact, PrepareRequestMessage, PrepareResponseMessage,
    RecoveryMessage, RecoveryRequestMessage,
};
use crate::{ChangeViewReason, ConsensusEvent, ConsensusService};
use neo_primitives::UInt256;
use neo_vm::ScriptBuilder;
use tokio::sync::mpsc;

#[tokio::test]
async fn recovery_without_prepare_request_does_not_sign_zero_hash_commit() {
    // A01: preparation_hash + M prepare votes without PrepareRequest / proposed
    // block hash must not cause this node to Commit over UInt256::zero.
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();

    let preparation_hash = UInt256::from_bytes(&[0xAB; 32]).expect("hash");
    let mut recovery = RecoveryMessage::new(0, 0, 1);
    recovery.preparation_hash = Some(preparation_hash);

    let mut preparation_messages = Vec::new();
    for (idx, key) in [(1u8, &keys[1]), (2, &keys[2]), (3, &keys[3])] {
        let mut prep_payload = ConsensusPayload::new(
            network,
            0,
            idx,
            0,
            ConsensusMessageType::PrepareResponse,
            PrepareResponseMessage::new(0, 0, idx, preparation_hash).serialize(),
        );
        sign_payload(&service, &mut prep_payload, key);
        preparation_messages.push(PreparationPayloadCompact {
            validator_index: idx,
            invocation_script: invocation_script(&prep_payload.witness),
        });
    }
    recovery.preparation_messages = preparation_messages;

    let mut payload = ConsensusPayload::new(
        network,
        0,
        1,
        0,
        ConsensusMessageType::RecoveryMessage,
        recovery.serialize(),
    );
    sign_payload(&service, &mut payload, &keys[1]);

    service.process_message(payload).unwrap();

    let mut saw_commit_broadcast = false;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BroadcastMessage(msg) = event
            && msg.message_type == ConsensusMessageType::Commit
        {
            saw_commit_broadcast = true;
        }
    }

    assert!(
        !saw_commit_broadcast,
        "must not broadcast Commit without a verified proposal"
    );
    assert!(
        service.context().commits.is_empty(),
        "must not occupy local commit slot for a zero-hash signature"
    );
    assert!(service.context().proposed_block_hash.is_none());
}

#[tokio::test]
async fn recovery_rejects_cross_view_prepare_request_replay() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);
    service.start(10, 1_000, UInt256::zero(), 0).unwrap();

    // Advance to view 4 where validator 0 is once again the primary (4 % 4 == 0).
    service.context.reset_for_new_view(4, 2_000);

    // Primary 0's signed view-0 PrepareRequest payload wrapped inside a view-4 RecoveryMessage.
    let stale_req = PrepareRequestMessage::new(10, 0, 0, 0, UInt256::zero(), 1_500, 1, vec![]);
    let mut stale_payload = ConsensusPayload::new(
        network,
        10,
        0,
        0,
        ConsensusMessageType::PrepareRequest,
        stale_req.serialize(),
    );
    sign_payload(&service, &mut stale_payload, &keys[0]);

    let mut recovery = RecoveryMessage::new(10, 4, 2);
    recovery.prepare_request_message = Some(stale_req);
    recovery
        .preparation_messages
        .push(PreparationPayloadCompact {
            validator_index: 0,
            invocation_script: invocation_script(&stale_payload.witness),
        });

    let mut recovery_payload = ConsensusPayload::new(
        network,
        10,
        2,
        4,
        ConsensusMessageType::RecoveryMessage,
        recovery.serialize(),
    );
    sign_payload(&service, &mut recovery_payload, &keys[2]);

    service.process_message(recovery_payload).unwrap();
    assert!(
        !service.context().prepare_request_received,
        "stale view-0 PrepareRequest replayed inside view-4 RecoveryMessage must be ignored"
    );
}

#[tokio::test]
async fn recovery_request_while_not_running_ignores_prestart_and_dedups_committed() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(2), keys[2].to_vec(), tx);

    // Pre-start (`!self.running && state == Initial`): must ignore RecoveryRequest.
    let req = RecoveryRequestMessage::new(0, 0, 1, 1_234);
    let mut prestart_payload = ConsensusPayload::new(
        network,
        0,
        1,
        0,
        ConsensusMessageType::RecoveryRequest,
        req.serialize(),
    );
    sign_payload(&service, &mut prestart_payload, &keys[1]);
    service.process_message(prestart_payload.clone()).unwrap();
    assert!(rx.try_recv().is_err());

    // Committed (`!self.running && state == Committed`): answers once, deduplicates repeat.
    service.start(0, 1_000, UInt256::zero(), 0).unwrap();
    service.context.state = crate::context::ConsensusState::Committed;
    service.running = false;

    service.process_message(prestart_payload.clone()).unwrap();
    let mut count = 0;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, ConsensusEvent::BroadcastMessage(p) if p.message_type == ConsensusMessageType::RecoveryMessage)
        {
            count += 1;
        }
    }
    assert_eq!(count, 1);

    service.process_message(prestart_payload).unwrap();
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, ConsensusEvent::BroadcastMessage(p) if p.message_type == ConsensusMessageType::RecoveryMessage)
        {
            count += 1;
        }
    }
    assert_eq!(count, 1, "replayed RecoveryRequest must be deduplicated");
}

#[tokio::test]
async fn check_commits_keeps_earlier_view_commits_and_purges_all_three_maps_for_invalid_current() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(1, 1_000, UInt256::zero(), 0).unwrap();
    service.context.reset_for_new_view(1, 2_000);

    let proposed_hash = UInt256::from([0x77; 32]);
    service.context.proposed_block_hash = Some(proposed_hash);

    // Off-view commit from view 0 retained as recovery evidence.
    let v0_sig = sign_commit(network, &UInt256::from([0x11; 32]), &keys[1]);
    service.context.add_commit(1, 0, v0_sig).unwrap();
    service.context.commit_invocations.insert(1, vec![0xAA]);

    // Invalid current-view commit from validator 2 alongside 2 valid current-view commits.
    service.context.add_commit(2, 1, vec![0xBB; 64]).unwrap();
    service.context.commit_invocations.insert(2, vec![0xCC]);
    service
        .context
        .add_commit(0, 1, sign_commit(network, &proposed_hash, &keys[0]))
        .unwrap();
    service
        .context
        .add_commit(3, 1, sign_commit(network, &proposed_hash, &keys[3]))
        .unwrap();

    service.check_commits().unwrap();

    // Earlier-view evidence survives; invalid current-view entry is evicted from all 3 maps.
    assert!(service.context().commits.contains_key(&1));
    assert!(!service.context().commits.contains_key(&2));
    assert!(!service.context().commit_view_numbers.contains_key(&2));
    assert!(!service.context().commit_invocations.contains_key(&2));
    assert!(!service.finalization_pending);
}

#[tokio::test]
async fn resume_seeds_last_seen_messages_and_uses_effective_block_time() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(
        network,
        validators.clone(),
        Some(0),
        keys[0].to_vec(),
        tx.clone(),
    );
    service.start(10, 1_000, UInt256::zero(), 0).unwrap();

    let bytes = service.context.to_bytes().unwrap();
    let recovered_ctx = crate::ConsensusContext::from_bytes(&bytes, validators, Some(0)).unwrap();
    let mut resumed = ConsensusService::with_context(network, recovered_ctx, keys[0].to_vec(), tx);
    resumed.resume(5_000, UInt256::zero(), 0).unwrap();

    assert_eq!(resumed.context().last_seen_messages.len(), 4);
    assert_eq!(resumed.context().count_failed(), 0);
    assert!(resumed.context().effective_block_time() > 0);
}

#[test]
fn resume_committed_backup_replays_existing_commit_after_one_block_interval() {
    let network = 1234;
    let (tx, mut rx) = mpsc::channel(16);
    let (validators, keys) = create_validators_with_keys(4);
    let mut backup =
        ConsensusService::new(network, validators.clone(), Some(0), keys[0].to_vec(), tx);
    let (height, view) = (5, 6);
    backup.start(height, 1_000, UInt256::zero(), 0).unwrap();
    backup.context.reset_for_new_view(view, 2_000);
    let primary = backup.context.primary_index();
    assert_eq!(primary, 3);
    // The primary's request, our response and one other response give M.
    let mut request = ConsensusPayload::new(
        network,
        height,
        primary,
        view,
        ConsensusMessageType::PrepareRequest,
        PrepareRequestMessage::new(height, view, primary, 0, UInt256::zero(), 3_000, 1, vec![])
            .serialize(),
    );
    sign_payload(&backup, &mut request, &keys[primary as usize]);
    backup.process_message(request).unwrap();
    let mut response = ConsensusPayload::new(
        network,
        height,
        1,
        view,
        ConsensusMessageType::PrepareResponse,
        PrepareResponseMessage::new(height, view, 1, backup.context.preparation_hash.unwrap())
            .serialize(),
    );
    sign_payload(&backup, &mut response, &keys[1]);
    backup.process_message(response).unwrap();
    let next = |rx: &mut mpsc::Receiver<ConsensusEvent>, kind| {
        let ConsensusEvent::BroadcastMessage(payload) = rx.try_recv().expect("expected broadcast")
        else {
            panic!("expected a consensus payload")
        };
        assert_eq!(payload.message_type, kind);
        payload
    };
    next(&mut rx, ConsensusMessageType::PrepareResponse);
    let commit = next(&mut rx, ConsensusMessageType::Commit);
    let record = commit.commit_persistence.as_ref().unwrap();
    record.validate().unwrap();
    drop(backup);

    // Restart from exactly the record the node must save before sending.
    let ctx =
        crate::ConsensusContext::from_bytes(&record.recovery_state, validators, Some(0)).unwrap();
    let (tx, mut rx) = mpsc::channel(16);
    let mut resumed = ConsensusService::with_context(network, ctx, keys[0].to_vec(), tx);
    let (start, period) = (5_000, 2_500);
    resumed.set_expected_block_time(period);
    resumed.resume(start, UInt256::zero(), 0).unwrap();
    assert!(resumed.context().has_sent_commit());
    assert_eq!(resumed.context().count_commits_for_current_view(), 1);
    resumed.on_timer_tick(start + period).unwrap();
    assert!(rx.try_recv().is_err());
    resumed.on_timer_tick(start + period + 1).unwrap();
    let recovery = next(&mut rx, ConsensusMessageType::RecoveryMessage);
    let message = RecoveryMessage::deserialize(&recovery.data, height, view, 0).unwrap();
    assert_eq!(message.commit_messages.len(), 1);
    assert_eq!(message.commit_messages[0].signature, commit.data);
    assert!(
        recovery
            .commit_persistence
            .unwrap()
            .covers_commit(height, view, 0, &commit.data)
    );
    next(&mut rx, ConsensusMessageType::RecoveryRequest);
    assert!(rx.try_recv().is_err());
    assert_eq!(resumed.context().view_number, view);
    assert_eq!(resumed.context().get_timeout(), period * 2);
}

#[test]
fn resume_uncommitted_backup_keeps_view_backoff() {
    let (tx, _rx) = mpsc::channel(16);
    let (validators, keys) = create_validators_with_keys(4);
    let mut backup = ConsensusService::new(
        1234,
        validators.clone(),
        Some(0),
        keys[0].to_vec(),
        tx.clone(),
    );
    backup.start(5, 1_000, UInt256::zero(), 0).unwrap();
    backup.context.reset_for_new_view(6, 2_000);
    let bytes = backup.context.to_bytes().unwrap();
    let ctx = crate::ConsensusContext::from_bytes(&bytes, validators, Some(0)).unwrap();
    let mut resumed = ConsensusService::with_context(1234, ctx, keys[0].to_vec(), tx);
    resumed.set_expected_block_time(2_500);
    resumed.resume(5_000, UInt256::zero(), 0).unwrap();
    assert!(!resumed.context().has_sent_commit());
    assert_eq!(resumed.context().get_timeout(), 2_500 << 7);
}

#[tokio::test]
async fn recovery_message_omits_change_views_without_non_empty_invocation() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(5, 1_000, UInt256::zero(), 0).unwrap();

    // Validator 1 has a recorded ChangeView with a non-empty witness; validator 2 has an empty
    // invocation (e.g., recovered or TxInvalid compact omission) and validator 3 has none.
    service
        .context
        .add_change_view(1, 1, crate::ChangeViewReason::Timeout, 2_000)
        .unwrap();
    service
        .context
        .change_view_invocations
        .insert(1, vec![0x40, 0x01]);
    service
        .context
        .add_change_view(2, 1, crate::ChangeViewReason::TxInvalid, 2_100)
        .unwrap();
    service.context.change_view_invocations.insert(2, vec![]);
    service
        .context
        .add_change_view(3, 1, crate::ChangeViewReason::Timeout, 2_200)
        .unwrap();
    service.context.reset_for_new_view(1, 2_500);

    let recovery = service.build_recovery_message().unwrap();
    let indices: Vec<u8> = recovery
        .change_view_messages
        .iter()
        .map(|entry| entry.validator_index)
        .collect();
    assert_eq!(indices, vec![1]);
    assert_eq!(
        recovery.change_view_messages[0].invocation_script,
        vec![0x40, 0x01]
    );
}

#[tokio::test]
async fn recovery_message_emits_no_change_views_in_view_zero() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(5, 1_000, UInt256::zero(), 0).unwrap();

    // Live ChangeView(0 -> 1) votes exist before view 1 is entered.
    service
        .context
        .add_change_view(1, 1, ChangeViewReason::Timeout, 1_111)
        .unwrap();
    service
        .context
        .change_view_invocations
        .insert(1, invocation_script(&[0xAA; 64]));

    let recovery = service.build_recovery_message().unwrap();
    assert!(
        recovery.change_view_messages.is_empty(),
        "view 0 RecoveryMessage must not emit live ChangeView votes before transition"
    );
}

#[tokio::test]
async fn subsequent_tx_invalid_change_view_preserves_last_change_views_snapshot() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(5, 1_000, UInt256::zero(), 0).unwrap();

    // Transition 0 -> 1 captures the view-change proof in last_change_views.
    let v0_proof = invocation_script(&[0x5A; 64]);
    service
        .context
        .add_change_view(1, 1, ChangeViewReason::Timeout, 1_111)
        .unwrap();
    service
        .context
        .change_view_invocations
        .insert(1, v0_proof.clone());
    service.context.reset_for_new_view(1, 1_500);

    // Later in view 1, validator 1 sends a ChangeView(1 -> 2, TxInvalid) with empty invocation.
    service
        .context
        .add_change_view(1, 2, ChangeViewReason::TxInvalid, 2_222)
        .unwrap();
    service.context.change_view_invocations.remove(&1);

    let recovery = service.build_recovery_message().unwrap();
    assert_eq!(recovery.change_view_messages.len(), 1);
    assert_eq!(recovery.change_view_messages[0].validator_index, 1);
    assert_eq!(recovery.change_view_messages[0].original_view_number, 0);
    assert_eq!(recovery.change_view_messages[0].timestamp, 1_111);
    assert_eq!(recovery.change_view_messages[0].invocation_script, v0_proof);
}

#[tokio::test]
async fn stale_change_view_during_recovery_does_not_emit_recovery_message() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(2), keys[2].to_vec(), tx);
    service.start(5, 1_000, UInt256::zero(), 0).unwrap();
    service.context.reset_for_new_view(1, 2_000);

    // Build a stale ChangeView (view_number = 0 -> new_view_number = 1 <= current view 1)
    // from validator 1, which normally selects validator 2 (`(1 + 1) % 4 == 2`) to respond.
    let stale_cv =
        crate::messages::ChangeViewMessage::new(5, 0, 1, 2_000, crate::ChangeViewReason::Timeout);
    let mut stale_payload = ConsensusPayload::new(
        network,
        5,
        1,
        0,
        ConsensusMessageType::ChangeView,
        stale_cv.serialize(),
    );
    sign_payload(&service, &mut stale_payload, &keys[1]);

    // While replaying a RecoveryMessage (`is_recovering = true`), stale ChangeViews
    // must NOT trigger outbound RecoveryMessage responses.
    service.is_recovering = true;
    service.on_change_view(&stale_payload).unwrap();
    assert!(
        rx.try_recv().is_err(),
        "stale ChangeView replayed inside RecoveryMessage must not broadcast RecoveryMessage"
    );

    // Outside recovery replay, the same stale ChangeView triggers a RecoveryMessage response.
    service.is_recovering = false;
    service.on_change_view(&stale_payload).unwrap();
    let mut recovery_count = 0;
    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            ConsensusEvent::BroadcastMessage(p)
                if p.message_type == ConsensusMessageType::RecoveryMessage
        ) {
            recovery_count += 1;
        }
    }
    assert_eq!(
        recovery_count, 1,
        "live stale ChangeView should emit one RecoveryMessage response"
    );
}

#[tokio::test]
async fn committed_validator_never_broadcasts_second_commit_or_prepare_response_in_new_view() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);
    service.start(5, 1_000, UInt256::zero(), 0).unwrap();
    while rx.try_recv().is_ok() {}

    // Validator 1 commits in view 0 for proposal A.
    let proposal_a = UInt256::from([0x11; 32]);
    let sig_a = sign_commit(network, &proposal_a, &keys[1]);
    service.context.proposed_block_hash = Some(proposal_a);
    service.context.add_commit(1, 0, sig_a.clone()).unwrap();
    assert!(service.context.has_sent_commit());

    // Advance to view 1 where validator 0 is primary, with a competing proposal B and M prepare responses.
    service.context.reset_for_new_view(1, 2_000);
    let proposal_b = UInt256::from([0x22; 32]);
    service.context.proposed_block_hash = Some(proposal_b);
    service.context.preparation_hash = Some(UInt256::from([0x33; 32]));
    service.context.prepare_request_received = true;
    service
        .context
        .add_prepare_response(0, vec![0xAA], None)
        .unwrap();
    service
        .context
        .add_prepare_response(2, vec![0xBB], None)
        .unwrap();
    service
        .context
        .add_prepare_response(3, vec![0xCC], None)
        .unwrap();

    service.send_prepare_response().unwrap();
    service.check_prepare_responses().unwrap();
    service.try_broadcast_own_commit().unwrap();

    while let Ok(ev) = rx.try_recv() {
        if let ConsensusEvent::BroadcastMessage(p) = ev {
            assert!(
                !matches!(
                    p.message_type,
                    ConsensusMessageType::Commit | ConsensusMessageType::PrepareResponse
                ),
                "committed validator must never emit {:?} in a subsequent view",
                p.message_type
            );
        }
    }
    assert_eq!(
        service.context.commits.get(&1).map(Vec::as_slice),
        Some(sig_a.as_slice())
    );
    assert_eq!(
        service.context.commit_view_numbers.get(&1).copied(),
        Some(0)
    );
}

#[tokio::test]
async fn on_commit_rejects_cross_view_replay_and_delays_timer_extension_until_verified() {
    use crate::ConsensusError;

    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(5, 1_000, UInt256::zero(), 0).unwrap();

    // Validator 1 sent Commit in view 0; round advanced to view 1.
    let v0_sig = sign_commit(network, &UInt256::from([0x11; 32]), &keys[1]);
    service.context.add_commit(1, 0, v0_sig).unwrap();
    let now = crate::service::helpers::current_timestamp();
    service.context.reset_for_new_view(1, now);
    let deadline = |ctx: &crate::context::ConsensusContext| {
        ctx.view_start_time.saturating_add(ctx.get_timeout())
    };
    let initial_deadline = deadline(&service.context);

    // 1. Pre-proposal Commit in view 1 from validator 2 buffers and extends the timer (C# parity).
    let proposed_hash = UInt256::from([0x77; 32]);
    let valid_v2_sig = sign_commit(network, &proposed_hash, &keys[2]);
    let mut p2 = ConsensusPayload::new(
        network,
        5,
        2,
        1,
        ConsensusMessageType::Commit,
        valid_v2_sig.clone(),
    );
    sign_payload(&service, &mut p2, &keys[2]);
    service.on_commit(&p2).unwrap();
    let pending_deadline = deadline(&service.context);
    assert!(pending_deadline > initial_deadline);
    assert!(service.pending_commits.contains_key(&2));

    // Duplicate pre-proposal Commit for pending validator 2 must fail without changing timer.
    let mut p2_dup = ConsensusPayload::new(
        network,
        5,
        2,
        1,
        ConsensusMessageType::Commit,
        vec![0xFF; 64],
    );
    sign_payload(&service, &mut p2_dup, &keys[2]);
    assert!(matches!(
        service.on_commit(&p2_dup),
        Err(ConsensusError::AlreadyReceived(2))
    ));
    assert_eq!(deadline(&service.context), pending_deadline);

    // 2. Install proposal hash; promoting pending validator 2's commit retains the extended timer.
    service.context.proposed_block_hash = Some(proposed_hash);
    service.promote_pending_commits().unwrap();
    assert!(service.context.commits.contains_key(&2));
    let baseline_deadline = deadline(&service.context);
    assert!(baseline_deadline >= pending_deadline);

    // 3. Cross-view Commit(view=1) from validator 1 (already committed in view 0) fails upfront without extending timer.
    let mut p1_v1 = ConsensusPayload::new(
        network,
        5,
        1,
        1,
        ConsensusMessageType::Commit,
        sign_commit(network, &proposed_hash, &keys[1]),
    );
    sign_payload(&service, &mut p1_v1, &keys[1]);
    assert!(matches!(
        service.on_commit(&p1_v1),
        Err(ConsensusError::AlreadyReceived(1))
    ));
    assert_eq!(deadline(&service.context), baseline_deadline);

    // 4. Witness-valid Commit(view=1) from validator 3 with invalid block signature fails without extending timer.
    let mut p3_bad = ConsensusPayload::new(
        network,
        5,
        3,
        1,
        ConsensusMessageType::Commit,
        vec![0xAB; 64],
    );
    sign_payload(&service, &mut p3_bad, &keys[3]);
    assert!(matches!(
        service.on_commit(&p3_bad),
        Err(ConsensusError::SignatureVerificationFailed { .. })
    ));
    assert_eq!(deadline(&service.context), baseline_deadline);

    // 5. Witness-valid and block-signature-valid Commit from validator 3 succeeds and advances timer.
    let mut p3_ok = ConsensusPayload::new(
        network,
        5,
        3,
        1,
        ConsensusMessageType::Commit,
        sign_commit(network, &proposed_hash, &keys[3]),
    );
    sign_payload(&service, &mut p3_ok, &keys[3]);
    service.on_commit(&p3_ok).unwrap();
    assert!(service.context.commits.contains_key(&3));
    assert!(deadline(&service.context) > baseline_deadline);
}

#[tokio::test]
async fn higher_view_commit_stored_and_reconciled_on_prepare_request() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    // Start validator 1 at block 0, view 0 (view 1 primary is (0 - 1) mod 4 = 3).
    let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);
    service.start(0, 1_000, UInt256::zero(), 0).unwrap();

    // Build view-1 PrepareRequest from validator 3.
    let mut prep_req_payload = ConsensusPayload::new(
        network,
        0,
        3,
        1,
        ConsensusMessageType::PrepareRequest,
        PrepareRequestMessage::new(0, 1, 3, 0, UInt256::zero(), 2_000, 9, Vec::new()).serialize(),
    );
    sign_payload(&service, &mut prep_req_payload, &keys[3]);
    let expected_block_hash = compute_header_hash(
        0,
        UInt256::zero(),
        compute_merkle_root(&[]),
        2_000,
        9,
        0,
        3,
        service.context().next_consensus_address(),
    );

    // Validator 2 sends a valid view-1 Commit while we are still in view 0.
    let valid_sig = sign_commit(network, &expected_block_hash, &keys[2]);
    let mut valid_commit = ConsensusPayload::new(
        network,
        0,
        2,
        1,
        ConsensusMessageType::Commit,
        CommitMessage::new(0, 1, 2, valid_sig).serialize(),
    );
    sign_payload(&service, &mut valid_commit, &keys[2]);
    service.process_message(valid_commit).unwrap();
    assert!(service.context().commits.contains_key(&2));

    // Validator 0 sends a bogus-signature view-1 Commit while we are still in view 0.
    let mut bogus_commit = ConsensusPayload::new(
        network,
        0,
        0,
        1,
        ConsensusMessageType::Commit,
        CommitMessage::new(0, 1, 0, vec![0xAA; 64]).serialize(),
    );
    sign_payload(&service, &mut bogus_commit, &keys[0]);
    service.process_message(bogus_commit).unwrap();
    assert!(service.context().commits.contains_key(&0));

    // Move to view 1 and receive view-1 PrepareRequest: bogus commit must be evicted, valid commit kept.
    service.context.reset_for_new_view(1, 2_500);
    service.process_message(prep_req_payload).unwrap();
    assert!(service.context().commits.contains_key(&2));
    assert!(!service.context().commits.contains_key(&0));

    // Now valid view-1 commits from validator 1 and 3 finalize the block (M = 3).
    for v in [1u8, 3u8] {
        let sig = sign_commit(network, &expected_block_hash, &keys[v as usize]);
        let mut commit = ConsensusPayload::new(
            network,
            0,
            v,
            1,
            ConsensusMessageType::Commit,
            CommitMessage::new(0, 1, v, sig).serialize(),
        );
        sign_payload(&service, &mut commit, &keys[v as usize]);
        service.process_message(commit).unwrap();
    }
    let committed = std::iter::from_fn(|| rx.try_recv().ok())
        .any(|ev| matches!(ev, ConsensusEvent::BlockCommitted { block_index: 0, .. }));
    assert!(committed);
}

#[tokio::test]
async fn recovery_message_prepares_before_commits_and_gates_commits_on_commit_sent() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);
    service.start(0, 1_000, UInt256::zero(), 0).unwrap();

    // Validator 2 already recorded a Commit, but local node (1) has not sent Commit yet:
    // build_recovery_message must omit CommitPayloads until has_sent_commit() is true.
    service.context.add_commit(2, 0, vec![0x33; 64]).unwrap();
    service
        .context
        .commit_invocations
        .insert(2, vec![0x0C, 0x40]);
    assert!(
        service
            .build_recovery_message()
            .unwrap()
            .commit_messages
            .is_empty()
    );

    // Verify a single RecoveryMessage carrying PrepareRequest + 3 Commits sets proposed_block_hash
    // before validating the commits and finalizes the block.
    service.context.reset_for_new_block(1, 2_000);
    let mut prep_req_payload = ConsensusPayload::new(
        network,
        1,
        1, // view 0 primary for block 1
        0,
        ConsensusMessageType::PrepareRequest,
        PrepareRequestMessage::new(1, 0, 1, 0, UInt256::zero(), 2_500, 7, Vec::new()).serialize(),
    );
    sign_payload(&service, &mut prep_req_payload, &keys[1]);
    let block_hash = compute_header_hash(
        0,
        UInt256::zero(),
        compute_merkle_root(&[]),
        2_500,
        7,
        1,
        1,
        service.context().next_consensus_address(),
    );

    let mut recovery = RecoveryMessage::new(1, 0, 2);
    recovery.prepare_request_message = Some(PrepareRequestMessage::new(
        1,
        0,
        1,
        0,
        UInt256::zero(),
        2_500,
        7,
        Vec::new(),
    ));
    recovery
        .preparation_messages
        .push(PreparationPayloadCompact {
            validator_index: 1,
            invocation_script: invocation_script(&prep_req_payload.witness),
        });
    for v in 0..=2u8 {
        let sig = sign_commit(network, &block_hash, &keys[v as usize]);
        let mut commit_payload = ConsensusPayload::new(
            network,
            1,
            v,
            0,
            ConsensusMessageType::Commit,
            CommitMessage::new(1, 0, v, sig.clone()).serialize(),
        );
        sign_payload(&service, &mut commit_payload, &keys[v as usize]);
        recovery.commit_messages.push(CommitPayloadCompact {
            view_number: 0,
            validator_index: v,
            signature: sig,
            invocation_script: invocation_script(&commit_payload.witness),
        });
    }

    let mut rec_payload = ConsensusPayload::new(
        network,
        1,
        2,
        0,
        ConsensusMessageType::RecoveryMessage,
        recovery.serialize(),
    );
    sign_payload(&service, &mut rec_payload, &keys[2]);
    service.process_message(rec_payload).unwrap();

    let committed = std::iter::from_fn(|| rx.try_recv().ok())
        .any(|ev| matches!(ev, ConsensusEvent::BlockCommitted { block_index: 1, .. }));
    assert!(committed);
}

#[tokio::test]
async fn recovery_message_preserves_higher_view_commits() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);
    service.start(5, 1_000, UInt256::zero(), 0).unwrap();

    // RecoveryMessage is at view 0 (<= context.view_number == 0), carrying a commit
    // produced in view 2 (> context.view_number) by validator 2.
    let block_hash = UInt256::from([0x44; 32]);
    let sig = sign_commit(network, &block_hash, &keys[2]);
    let mut commit_payload = ConsensusPayload::new(
        network,
        5,
        2,
        2,
        ConsensusMessageType::Commit,
        CommitMessage::new(5, 2, 2, sig.clone()).serialize(),
    );
    sign_payload(&service, &mut commit_payload, &keys[2]);

    let mut recovery = RecoveryMessage::new(5, 0, 0);
    recovery.commit_messages.push(CommitPayloadCompact {
        view_number: 2,
        validator_index: 2,
        signature: sig,
        invocation_script: invocation_script(&commit_payload.witness),
    });

    let mut rec_payload = ConsensusPayload::new(
        network,
        5,
        0,
        0,
        ConsensusMessageType::RecoveryMessage,
        recovery.serialize(),
    );
    sign_payload(&service, &mut rec_payload, &keys[0]);

    service.process_message(rec_payload).unwrap();
    assert!(
        service.context().commits.contains_key(&2),
        "RecoveryMessage must preserve commits with view_number > context.view_number"
    );
    assert_eq!(
        service.context().commit_view_numbers.get(&2).copied(),
        Some(2)
    );
}

#[tokio::test]
async fn pre_proposal_self_commit_locks_commit_sent_and_responds_with_recovery_message() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(7);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(1, 1_000, UInt256::zero(), 0).unwrap();
    while rx.try_recv().is_ok() {}

    // Local node (index 0) receives its own validly signed view-0 Commit before PrepareRequest
    // (e.g. recovered from peers after restart).
    let sig = sign_commit(network, &UInt256::from([0x55; 32]), &keys[0]);
    let mut self_commit = ConsensusPayload::new(
        network,
        1,
        0,
        0,
        ConsensusMessageType::Commit,
        CommitMessage::new(1, 0, 0, sig).serialize(),
    );
    sign_payload(&service, &mut self_commit, &keys[0]);
    service.process_message(self_commit).unwrap();

    assert!(service.pending_commits.contains_key(&0));
    assert!(
        service.context().has_sent_commit(),
        "pending pre-proposal self commit must set has_sent_commit()"
    );
    // Out-of-window requester must still receive a RecoveryMessage because CommitSent is locked.
    assert!(service.should_send_recovery_response(0).unwrap());

    // ChangeView must be suppressed while CommitSent is locked.
    let _ = service.request_change_view(ChangeViewReason::Timeout, 2_000);
    let emitted_cv = std::iter::from_fn(|| rx.try_recv().ok()).any(|ev| {
        matches!(
            ev,
            ConsensusEvent::BroadcastMessage(p)
                if p.message_type == ConsensusMessageType::ChangeView
        )
    });
    assert!(
        !emitted_cv,
        "pre-proposal self Commit must block ChangeView"
    );

    // RecoveryRequest from validator 0 must return RecoveryMessage containing validator 0's commit.
    let mut rec_req = ConsensusPayload::new(
        network,
        1,
        0,
        0,
        ConsensusMessageType::RecoveryRequest,
        RecoveryRequestMessage::new(1, 0, 0, 2_500).serialize(),
    );
    sign_payload(&service, &mut rec_req, &keys[0]);
    service.process_message(rec_req).unwrap();

    let rec_payload = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|ev| match ev {
            ConsensusEvent::BroadcastMessage(p)
                if p.message_type == ConsensusMessageType::RecoveryMessage =>
            {
                Some(p)
            }
            _ => None,
        })
        .expect("must broadcast RecoveryMessage on RecoveryRequest when self commit is pending");
    let decoded = RecoveryMessage::deserialize(&rec_payload.data, 1, 0, 0).unwrap();
    assert!(
        decoded
            .commit_messages
            .iter()
            .any(|c| c.validator_index == 0),
        "RecoveryMessage must include pending pre-proposal commit from validator 0"
    );
}

#[tokio::test]
async fn same_view_pre_proposal_self_commit_reconciles_and_emits_prepare_response() {
    let network = 0x4E454F;
    let (validators, keys) = create_validators_with_keys(7);

    // Block 1 view 0 primary is (1 - 0) % 7 = 1; test from backup validator 0.
    for valid_sig in [true, false] {
        let (tx, mut rx) = mpsc::channel(100);
        let mut service =
            ConsensusService::new(network, validators.clone(), Some(0), keys[0].to_vec(), tx);
        service.start(1, 1_000, UInt256::zero(), 0).unwrap();
        while rx.try_recv().is_ok() {}

        let req_msg = PrepareRequestMessage::new(1, 0, 1, 0, UInt256::zero(), 1_500, 42, vec![]);
        let mut req_payload = ConsensusPayload::new(
            network,
            1,
            1,
            0,
            ConsensusMessageType::PrepareRequest,
            req_msg.serialize(),
        );
        sign_payload(&service, &mut req_payload, &keys[1]);

        let expected_hash = compute_header_hash(
            service.context.version,
            service.context.prev_hash,
            compute_merkle_root(&[]),
            1_500,
            42,
            1,
            1,
            service.context.next_consensus_address(),
        );
        let commit_hash = if valid_sig {
            expected_hash
        } else {
            UInt256::from([0x99; 32])
        };
        let sig = sign_commit(network, &commit_hash, &keys[0]);
        let mut self_commit = ConsensusPayload::new(
            network,
            1,
            0,
            0,
            ConsensusMessageType::Commit,
            CommitMessage::new(1, 0, 0, sig).serialize(),
        );
        sign_payload(&service, &mut self_commit, &keys[0]);

        service.process_message(self_commit).unwrap();
        assert!(service.pending_commits.contains_key(&0));
        assert!(service.context().has_sent_commit());

        service.process_message(req_payload).unwrap();

        let emitted: Vec<ConsensusMessageType> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|ev| match ev {
                ConsensusEvent::BroadcastMessage(p) => Some(p.message_type),
                _ => None,
            })
            .collect();
        assert!(
            emitted.contains(&ConsensusMessageType::PrepareResponse),
            "valid_sig={valid_sig}: expected PrepareResponse matching C# v3.11.3 / NeoGo, got {emitted:?}"
        );
        assert!(
            !emitted.contains(&ConsensusMessageType::Commit),
            "valid_sig={valid_sig}: must not emit duplicate Commit"
        );
        assert_eq!(service.context().commits.contains_key(&0), valid_sig);
        assert!(service.pending_commits.is_empty());
    }
}

#[tokio::test]
async fn test_proposal_fail_keeps_clean_ctx() {
    let network = 0x4E454F;
    let (validators, keys) = create_validators_with_keys(4);
    let (tx, rx) = mpsc::channel(10);
    // Block 1 view 0 primary is index 1.
    let mut service = ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx);
    service.start(1, 1_000, UInt256::zero(), 0).unwrap();
    service.context.mark_proposal_requested();
    drop(rx);

    assert!(service.on_transactions_received(vec![]).is_err());
    assert!(!service.context().prepare_request_received);
    assert!(service.context().proposed_block_hash.is_none());
    assert!(service.context().preparation_hash.is_none());
}

#[tokio::test]
async fn test_recovery_req_rate_limit() {
    let network = 0x4E454F;
    let (validators, keys) = create_validators_with_keys(4);
    let (tx, mut rx) = mpsc::channel(100);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(1, 1_000, UInt256::zero(), 0).unwrap();
    while rx.try_recv().is_ok() {}

    // Rotate validator 3 (0 is chosen for requester 3 because (3 + 1) % 4 == 0).
    for nonce in 0..6u64 {
        let mut req = ConsensusPayload::new(
            network,
            1,
            3,
            0,
            ConsensusMessageType::RecoveryRequest,
            RecoveryRequestMessage::new(1, 0, 3, 1_000 + nonce).serialize(),
        );
        sign_payload(&service, &mut req, &keys[3]);
        service.process_message(req).unwrap();
    }
    let replies = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|ev| {
            matches!(
                ev,
                ConsensusEvent::BroadcastMessage(p)
                    if p.message_type == ConsensusMessageType::RecoveryMessage
            )
        })
        .count();
    assert_eq!(replies, 4);
}

#[tokio::test]
async fn test_recovery_cv_skips_known_and_caches_bad() {
    let network = 0x4E454F;
    let (validators, keys) = create_validators_with_keys(4);
    let (tx, _rx) = mpsc::channel(100);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(1, 1_000, UInt256::zero(), 0).unwrap();
    service
        .context
        .add_change_view(1, 2, ChangeViewReason::Timeout, 1_000)
        .unwrap();

    let known_cv = ChangeViewPayloadCompact {
        validator_index: 1,
        original_view_number: 1,
        timestamp: 1_000,
        invocation_script: vec![0x0c, 64]
            .into_iter()
            .chain(std::iter::repeat_n(0x11, 64))
            .collect(),
    };
    let mut bad_cv = known_cv.clone();
    bad_cv.validator_index = 2;

    let mut rec = RecoveryMessage::new(1, 2, 3);
    rec.change_view_messages = vec![known_cv, bad_cv];
    let mut payload = ConsensusPayload::new(
        network,
        1,
        3,
        2,
        ConsensusMessageType::RecoveryMessage,
        rec.serialize(),
    );
    sign_payload(&service, &mut payload, &keys[3]);

    service.signature_verification_count.set(0);
    service.process_message(payload.clone()).unwrap();
    // 1 outer RecoveryMessage sig + 6 candidate reasons for bad_cv (0 for known_cv).
    assert_eq!(service.signature_verification_count.get(), 7);

    // Re-send under a new payload hash so the compact CV rejection cache is hit.
    rec.change_view_messages.remove(0);
    let mut payload2 = ConsensusPayload::new(
        network,
        1,
        2,
        2,
        ConsensusMessageType::RecoveryMessage,
        rec.serialize(),
    );
    sign_payload(&service, &mut payload2, &keys[2]);
    service.signature_verification_count.set(0);
    service.process_message(payload2).unwrap();
    assert_eq!(service.signature_verification_count.get(), 1);
}

#[tokio::test]
async fn test_commit_step2_retry_reuses_sig() {
    use crate::signer::{ConsensusSignContext, ConsensusSigner};
    use crate::{ConsensusError, ConsensusResult};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct FlakySigner {
        key: [u8; 32],
        block_calls: AtomicUsize,
        fail_env_once: std::sync::atomic::AtomicBool,
    }
    impl ConsensusSigner for FlakySigner {
        fn can_sign(&self, _hash: &neo_primitives::UInt160) -> bool {
            true
        }
        fn sign(
            &self,
            data: &[u8],
            _hash: &neo_primitives::UInt160,
            ctx: &ConsensusSignContext,
        ) -> ConsensusResult<Vec<u8>> {
            if ctx.commit_block_hash {
                self.block_calls.fetch_add(1, Ordering::SeqCst);
            } else if ctx.message_type == ConsensusMessageType::Commit
                && self.fail_env_once.swap(false, Ordering::SeqCst)
            {
                return Err(ConsensusError::state_error("transient step2 error"));
            }
            let sig = neo_cryptography::Secp256r1Crypto::sign_prehash(
                &neo_cryptography::Crypto::sha256(data),
                &self.key,
            )
            .unwrap();
            Ok(sig.to_vec())
        }
    }

    let network = 0x4E454F;
    let (validators, keys) = create_validators_with_keys(4);
    let (tx, _rx) = mpsc::channel(100);
    let signer = Arc::new(FlakySigner {
        key: keys[0],
        block_calls: AtomicUsize::new(0),
        fail_env_once: std::sync::atomic::AtomicBool::new(true),
    });
    let mut service = ConsensusService::new(network, validators, Some(0), Vec::new(), tx);
    service.set_signer(Some(signer.clone()));
    service.start(1, 1_000, UInt256::zero(), 0).unwrap();
    let hash = UInt256::from([0x55; 32]);
    let prep = UInt256::from([0x66; 32]);
    service.context.proposed_block_hash = Some(hash);
    service.context.preparation_hash = Some(prep);
    service.context.prepare_request_received = true;
    service.context.mark_transactions_available();
    for idx in 1..3u8 {
        service
            .context
            .add_prepare_response(idx, vec![0x0c, 64], Some(prep))
            .unwrap();
    }

    assert!(service.try_broadcast_own_commit().is_err());
    assert_eq!(signer.block_calls.load(Ordering::SeqCst), 1);
    assert!(service.context().pending_commit_block_sig.is_some());

    assert!(service.try_broadcast_own_commit().is_ok());
    assert_eq!(signer.block_calls.load(Ordering::SeqCst), 1);
    assert!(service.context().pending_commit_block_sig.is_none());
}

#[tokio::test]
async fn test_forged_primary_prep_resp_no_liveness() {
    let network = 0x4E454F;
    let (validators, _keys) = create_validators_with_keys(4);
    let (tx, _rx) = mpsc::channel(100);
    let mut service = ConsensusService::new(network, validators, Some(1), Vec::new(), tx);
    service.start(4, 1_000, UInt256::zero(), 0).unwrap();
    let primary = service.context.primary_index();
    assert_ne!(primary, 1);
    let msg = PrepareResponseMessage::new(4, 0, primary, UInt256::from([0x11; 32]));
    let payload = ConsensusPayload {
        network,
        block_index: 4,
        validator_index: primary,
        view_number: 0,
        message_type: ConsensusMessageType::PrepareResponse,
        data: msg.serialize(),
        witness: vec![0xAA; 64],
        commit_persistence: None,
    };
    service.context.last_seen_messages.remove(&primary);
    assert!(service.process_message(payload).is_err());
    assert!(!service.context.last_seen_messages.contains_key(&primary));
}

#[tokio::test]
async fn test_pending_self_commit_replays_recovery_prepare() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(4, 1_000, UInt256::zero(), 0).unwrap();

    // Primary for block 4, view 0 is index 0. Build PrepareRequest for view 0.
    let req = PrepareRequestMessage::new(4, 0, 0, 0, UInt256::zero(), 1_500, 7, vec![]);
    let mut req_payload = ConsensusPayload::new(
        network,
        4,
        0,
        0,
        ConsensusMessageType::PrepareRequest,
        req.serialize(),
    );
    sign_payload(&service, &mut req_payload, &keys[0]);

    let next_consensus = compute_next_consensus_address(&service.context.validators);
    let expected_hash = compute_header_hash(
        0,
        UInt256::zero(),
        UInt256::zero(),
        1_500,
        7,
        4,
        0,
        next_consensus,
    );

    // Receive own view-0 Commit before PrepareRequest (buffered in pending_commit_views).
    let sig = sign_commit(network, &expected_hash, &keys[0]);
    let mut self_commit = ConsensusPayload::new(
        network,
        4,
        0,
        0,
        ConsensusMessageType::Commit,
        CommitMessage::new(4, 0, 0, sig).serialize(),
    );
    sign_payload(&service, &mut self_commit, &keys[0]);
    service.process_message(self_commit).unwrap();
    assert!(service.context().has_sent_commit());
    assert!(service.context().has_sent_commit_for_view(0));
    assert!(!service.context().has_sent_commit_for_view(1));
    assert!(service.context().proposed_block_hash.is_none());

    // RecoveryMessage with view-0 PrepareRequest must replay it and promote our pending commit.
    let mut recovery = RecoveryMessage::new(4, 0, 1);
    recovery.prepare_request_message = Some(req);
    recovery
        .preparation_messages
        .push(PreparationPayloadCompact {
            validator_index: 0,
            invocation_script: invocation_script(&req_payload.witness),
        });
    let mut recovery_payload = ConsensusPayload::new(
        network,
        4,
        1,
        0,
        ConsensusMessageType::RecoveryMessage,
        recovery.serialize(),
    );
    sign_payload(&service, &mut recovery_payload, &keys[1]);
    service.process_message(recovery_payload).unwrap();

    assert!(service.context().prepare_request_received);
    assert_eq!(service.context().proposed_block_hash, Some(expected_hash));
    assert!(service.context().commits.contains_key(&0));
    assert!(!service.pending_commits.contains_key(&0));
}

#[tokio::test]
async fn test_backpressure_on_own_commit_recovers_on_tick() {
    let network = 0x4E454F;
    // Bounded channel of size 1 lets us fill it to force ChannelSendError on own Commit broadcast.
    let (tx, mut rx) = mpsc::channel(1);
    let (validators, keys) = create_validators_with_keys(1);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(2, 1_000, UInt256::zero(), 0).unwrap();
    service.context.mark_proposal_requested();

    // Propose an empty block (N=1 -> quorum M=1). PrepareRequest fills the
    // capacity-1 channel so our own Commit broadcast hits ChannelSendError.
    let err = service.on_transactions_received(Vec::new());
    assert!(err.is_err(), "full channel must surface send error");
    assert!(service.finalization_pending);
    assert!(service.context.has_enough_commits());

    // Drain channel so the next timer tick retries check_commits and finalizes the block.
    while rx.try_recv().is_ok() {}
    service
        .on_timer_tick_with_reason(2_000, ChangeViewReason::Timeout)
        .unwrap();
    assert!(!service.running);
    let mut committed = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, ConsensusEvent::BlockCommitted { .. }) {
            committed = true;
        }
    }
    assert!(committed, "timer tick must finalize wedged commit quorum");
}

#[tokio::test]
async fn test_backpressure_on_proposal_and_max_view_recovery() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(1);
    let (validators, keys) = create_validators_with_keys(1);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);
    service.start(2, 1_000, UInt256::zero(), 0).unwrap();
    // Fill bounded channel before primary proposal tick.
    service
        .event_tx
        .try_send(ConsensusEvent::RequestTransactions {
            block_index: 0,
            max_count: 0,
        })
        .unwrap();
    let timer_before = service.context.view_start_time;
    let err = service.on_timer_tick_with_reason(16_001, ChangeViewReason::Timeout);
    assert!(matches!(
        err,
        Err(crate::ConsensusError::ChannelSendError(_))
    ));
    assert!(service.primary_proposal_pending());
    assert_eq!(service.context.view_start_time, timer_before);
    assert!(service.context.is_timed_out(16_001));

    // Draining lets the next tick emit RequestTransactions.
    let _ = rx.try_recv().unwrap();
    service
        .on_timer_tick_with_reason(16_002, ChangeViewReason::Timeout)
        .unwrap();
    assert!(!service.primary_proposal_pending());
    assert!(matches!(
        rx.try_recv(),
        Ok(ConsensusEvent::RequestTransactions { .. })
    ));

    // At view 255, full channel on request_recovery leaves timer untouched.
    service
        .event_tx
        .try_send(ConsensusEvent::RequestTransactions {
            block_index: 0,
            max_count: 0,
        })
        .unwrap();
    service.context.view_number = u8::MAX;
    service.context.view_start_time = 1_234;
    let err = service.request_change_view(ChangeViewReason::Timeout, 9_999);
    assert!(matches!(
        err,
        Err(crate::ConsensusError::ChannelSendError(_))
    ));
    assert_eq!(service.context.view_start_time, 1_234);
}

#[tokio::test]
async fn test_n7_recovery_confirms_txs_after_self_change_view_and_commit() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(7);
    let mut service = ConsensusService::new(
        network,
        validators.clone(),
        Some(1),
        keys[1].to_vec(),
        tx.clone(),
    );
    service.start(4, 1_000, UInt256::zero(), 0).unwrap();
    service
        .context
        .add_change_view(1, 1, ChangeViewReason::Timeout, 2_000)
        .unwrap();
    service.context.prepare_request_received = true;
    service.context.proposed_tx_hashes = vec![UInt256::from([0xAB; 32])];
    service.context.proposed_block_hash = Some(UInt256::from([0xCD; 32]));
    service.context.transactions_available = false;
    let sig = sign_commit(network, &UInt256::from([0xCD; 32]), &keys[1]);
    service.context.add_commit(1, 0, sig).unwrap();
    let saved = service.context.to_bytes().unwrap();

    // Simulate restart where `transactions_available` is false and `last_seen_messages` is reset.
    let mut restored =
        ConsensusService::new(network, validators.clone(), Some(1), keys[1].to_vec(), tx);
    restored.context =
        crate::context::ConsensusContext::from_bytes(&saved, validators, Some(1)).unwrap();
    restored.resume(1_000, UInt256::zero(), 0).unwrap();
    assert!(!restored.context.transactions_available);
    assert!(
        restored
            .context
            .not_accepting_payloads_due_to_view_changing()
    );

    restored
        .on_transactions_received(vec![UInt256::from([0xAB; 32])])
        .unwrap();
    assert!(restored.context.transactions_available);
}

#[tokio::test]
async fn recovery_updates_last_seen_for_verified_inner_validators() {
    use crate::messages::{
        ChangeViewMessage, ChangeViewPayloadCompact, CommitMessage, CommitPayloadCompact,
        PreparationPayloadCompact, PrepareRequestMessage, PrepareResponseMessage, RecoveryMessage,
    };
    use crate::service::helpers::invocation_script_from_signature;
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(7);
    let mut service =
        ConsensusService::new(network, validators.clone(), Some(6), keys[6].to_vec(), tx);
    let height = 10u32;
    service.start(height, 1_000, UInt256::zero(), 0).unwrap();
    // Seed peers at height - 1 so only verified inner payloads advance them to height.
    for idx in 0..6u8 {
        service.context.last_seen_messages.insert(idx, height - 1);
    }

    let primary = service.context.primary_index();
    let sign = |idx: u8, kind: ConsensusMessageType, data: Vec<u8>, view: u8| {
        let mut p = ConsensusPayload::new(network, height, idx, view, kind, data);
        sign_payload(&service, &mut p, &keys[idx as usize]);
        p.witness
    };

    // Valid ChangeView from validator 1 + invalid ChangeView from validator 2.
    let cv_ok = ChangeViewMessage::new(height, 0, 1, 2_000, ChangeViewReason::Timeout);
    let cv_ok_sig = sign(1, ConsensusMessageType::ChangeView, cv_ok.serialize(), 0);
    let cv_bad_sig = vec![0xEE; 64];

    // Valid PrepareRequest from primary.
    let req = PrepareRequestMessage::new(height, 0, primary, 0, UInt256::zero(), 1_000, 77, vec![]);
    let req_bytes = req.serialize();
    let mut req_payload = ConsensusPayload::new(
        network,
        height,
        primary,
        0,
        ConsensusMessageType::PrepareRequest,
        req_bytes,
    );
    sign_payload(&service, &mut req_payload, &keys[primary as usize]);
    let req_sig = req_payload.witness.clone();
    let prep_hash = service.dbft_payload_hash(&req_payload).unwrap();

    // Valid PrepareResponse from validator 5 (distinct from primary = 3 at height 10, view 0).
    let resp = PrepareResponseMessage::new(height, 0, 5, prep_hash);
    let resp_sig = sign(
        5,
        ConsensusMessageType::PrepareResponse,
        resp.serialize(),
        0,
    );

    // Valid Commit from validator 4 (off-view so witness-verified only, still updates liveness).
    let commit_sig = sign_commit(network, &UInt256::from([0x55; 32]), &keys[4]);
    let commit_msg = CommitMessage::new(height, 0, 4, commit_sig.clone());
    let commit_wit = sign(4, ConsensusMessageType::Commit, commit_msg.serialize(), 0);

    // Send ChangeViews inside a view-1 RecoveryMessage (exercises recovery.rs:106 branch).
    let mut cv_recovery = RecoveryMessage::new(height, 1, 0);
    cv_recovery.change_view_messages = vec![
        ChangeViewPayloadCompact {
            validator_index: 1,
            original_view_number: 0,
            timestamp: 2_000,
            invocation_script: invocation_script_from_signature(&cv_ok_sig),
        },
        ChangeViewPayloadCompact {
            validator_index: 2,
            original_view_number: 0,
            timestamp: 2_000,
            invocation_script: invocation_script_from_signature(&cv_bad_sig),
        },
    ];
    let mut cv_rec_payload = ConsensusPayload::new(
        network,
        height,
        0,
        1,
        ConsensusMessageType::RecoveryMessage,
        cv_recovery.serialize(),
    );
    sign_payload(&service, &mut cv_rec_payload, &keys[0]);
    service.process_message(cv_rec_payload).unwrap();

    // Send PrepareRequest, PrepareResponse, and Commit inside a view-0 RecoveryMessage.
    let mut recovery = RecoveryMessage::new(height, 0, 0);
    recovery.prepare_request_message = Some(req);
    recovery.preparation_messages = vec![
        PreparationPayloadCompact {
            validator_index: primary,
            invocation_script: invocation_script_from_signature(&req_sig),
        },
        PreparationPayloadCompact {
            validator_index: 5,
            invocation_script: invocation_script_from_signature(&resp_sig),
        },
    ];
    recovery.commit_messages = vec![CommitPayloadCompact {
        view_number: 0,
        validator_index: 4,
        signature: commit_sig,
        invocation_script: invocation_script_from_signature(&commit_wit),
    }];
    let mut rec_payload = ConsensusPayload::new(
        network,
        height,
        0,
        0,
        ConsensusMessageType::RecoveryMessage,
        recovery.serialize(),
    );
    sign_payload(&service, &mut rec_payload, &keys[0]);
    service.process_message(rec_payload).unwrap();

    assert_eq!(service.context().last_seen_messages.get(&0), Some(&height));
    assert_eq!(service.context().last_seen_messages.get(&1), Some(&height));
    assert_eq!(
        service.context().last_seen_messages.get(&2),
        Some(&(height - 1)),
        "invalid signature must not update last_seen_messages"
    );
    assert_eq!(service.context().last_seen_messages.get(&5), Some(&height));
    assert_eq!(service.context().last_seen_messages.get(&4), Some(&height));
    assert_eq!(
        service.context().last_seen_messages.get(&primary),
        Some(&height)
    );
}

#[tokio::test]
async fn test_backpressure_change_view_recovers() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(1);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service =
        ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx.clone());
    service.start(2, 1_000, UInt256::zero(), 0).unwrap();

    // Buffer a pre-proposal pending commit so we verify it is preserved on failure.
    service
        .pending_commits
        .insert(2, (0, vec![0xAA; 64], vec![0xBB; 2]));

    // Sub-case A: channel full when broadcasting ChangeAgreement inside change_view.
    tx.try_send(ConsensusEvent::RequestTransactions {
        block_index: 0,
        max_count: 0,
    })
    .unwrap();
    let mut last_err = None;
    for validator_index in 1..=3 {
        let msg = ChangeViewMessage::new(2, 0, validator_index, 1_500, ChangeViewReason::Timeout);
        let mut payload = ConsensusPayload::new(
            network,
            2,
            validator_index,
            0,
            ConsensusMessageType::ChangeView,
            msg.serialize(),
        );
        sign_payload(&service, &mut payload, &keys[validator_index as usize]);
        if let Err(err) = service.process_message(payload) {
            last_err = Some(err);
        }
    }
    assert!(matches!(
        last_err,
        Some(crate::ConsensusError::ChannelSendError(_))
    ));
    assert_eq!(service.context().view_number, 0);
    assert!(service.pending_commits.contains_key(&2));

    // First drain lets ChangeAgreement occupy the sole slot; ViewChanged still fails cleanly.
    while rx.try_recv().is_ok() {}
    assert!(matches!(
        service.on_timer_tick(1_000),
        Err(crate::ConsensusError::ChannelSendError(_))
    ));
    assert_eq!(service.context().view_number, 0);
    assert!(matches!(
        rx.try_recv(),
        Ok(ConsensusEvent::BroadcastMessage(p)) if p.message_type == ConsensusMessageType::ChangeView
    ));
    // Second tick needs only ViewChanged and completes the view transition.
    service.on_timer_tick(1_000).unwrap();
    assert_eq!(service.context().view_number, 1);
    let mut saw_view_changed = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            ConsensusEvent::ViewChanged {
                block_index: 2,
                old_view: 0,
                new_view: 1
            }
        ) {
            saw_view_changed = true;
        }
    }
    assert!(saw_view_changed, "timer tick must emit ViewChanged");

    // Sub-case B: ChangeAgreement takes the sole slot and ViewChanged hits backpressure;
    // duplicate ChangeView retries and completes the transition after drain.
    let (tx2, mut rx2) = mpsc::channel(1);
    let (validators2, keys2) = create_validators_with_keys(4);
    let mut svc2 = ConsensusService::new(
        network,
        validators2,
        Some(0),
        keys2[0].to_vec(),
        tx2.clone(),
    );
    svc2.start(3, 1_000, UInt256::zero(), 0).unwrap();
    svc2.pending_commits
        .insert(2, (0, vec![0xCC; 64], vec![0xDD; 2]));
    let mut last_err2 = None;
    for validator_index in 1..=3 {
        let msg = ChangeViewMessage::new(3, 0, validator_index, 1_500, ChangeViewReason::Timeout);
        let mut payload = ConsensusPayload::new(
            network,
            3,
            validator_index,
            0,
            ConsensusMessageType::ChangeView,
            msg.serialize(),
        );
        sign_payload(&svc2, &mut payload, &keys2[validator_index as usize]);
        if let Err(err) = svc2.process_message(payload) {
            last_err2 = Some(err);
        }
    }
    assert!(matches!(
        last_err2,
        Some(crate::ConsensusError::ChannelSendError(_))
    ));
    assert_eq!(svc2.context().view_number, 0);
    assert!(svc2.pending_commits.contains_key(&2));
    // Verify ChangeAgreement occupied the single slot and ViewChanged was not dropped silently.
    assert!(matches!(
        rx2.try_recv(),
        Ok(ConsensusEvent::BroadcastMessage(p)) if p.message_type == ConsensusMessageType::ChangeView
    ));
    let dup = ChangeViewMessage::new(3, 0, 1, 1_600, ChangeViewReason::Timeout);
    let mut dup_payload = ConsensusPayload::new(
        network,
        3,
        1,
        0,
        ConsensusMessageType::ChangeView,
        dup.serialize(),
    );
    sign_payload(&svc2, &mut dup_payload, &keys2[1]);
    svc2.process_message(dup_payload).unwrap();
    assert_eq!(svc2.context().view_number, 1);
    assert!(svc2.context().commits.contains_key(&2));
    assert!(matches!(
        rx2.try_recv(),
        Ok(ConsensusEvent::ViewChanged {
            block_index: 3,
            old_view: 0,
            new_view: 1
        })
    ));

    // Sub-case C: RecoveryMessage retry after channel drain advances view.
    let (tx3, mut rx3) = mpsc::channel(1);
    let (validators3, keys3) = create_validators_with_keys(4);
    let mut svc3 = ConsensusService::new(
        network,
        validators3,
        Some(0),
        keys3[0].to_vec(),
        tx3.clone(),
    );
    svc3.start(4, 1_000, UInt256::zero(), 0).unwrap();
    tx3.try_send(ConsensusEvent::RequestTransactions {
        block_index: 0,
        max_count: 0,
    })
    .unwrap();
    for validator_index in 1..=3 {
        let msg = ChangeViewMessage::new(4, 0, validator_index, 1_500, ChangeViewReason::Timeout);
        let mut payload = ConsensusPayload::new(
            network,
            4,
            validator_index,
            0,
            ConsensusMessageType::ChangeView,
            msg.serialize(),
        );
        sign_payload(&svc3, &mut payload, &keys3[validator_index as usize]);
        let _ = svc3.process_message(payload);
    }
    assert_eq!(svc3.context().view_number, 0);
    while rx3.try_recv().is_ok() {}
    let rec = RecoveryMessage::new(4, 1, 1);
    let mut rec_payload = ConsensusPayload::new(
        network,
        4,
        1,
        1,
        ConsensusMessageType::RecoveryMessage,
        rec.serialize(),
    );
    sign_payload(&svc3, &mut rec_payload, &keys3[1]);
    assert!(matches!(
        svc3.process_message(rec_payload.clone()),
        Err(crate::ConsensusError::ChannelSendError(_))
    ));
    assert_eq!(svc3.context().view_number, 0);
    assert!(matches!(
        rx3.try_recv(),
        Ok(ConsensusEvent::BroadcastMessage(p)) if p.message_type == ConsensusMessageType::ChangeView
    ));
    svc3.process_message(rec_payload).unwrap();
    assert_eq!(svc3.context().view_number, 1);
}

#[tokio::test]
async fn test_backpressure_prepare_response_recovers() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(1);
    let (validators, keys) = create_validators_with_keys(4);
    // Validator 1 is a backup in view 0 (primary is 0 for block 4, view 0).
    let mut service = ConsensusService::new(
        network,
        validators.clone(),
        Some(1),
        keys[1].to_vec(),
        tx.clone(),
    );
    service.start(4, 1_000, UInt256::zero(), 0).unwrap();
    tx.try_send(ConsensusEvent::RequestTransactions {
        block_index: 0,
        max_count: 0,
    })
    .unwrap();

    // Empty PrepareRequest triggers immediate send_prepare_response().
    let primary = service.context().primary_index();
    let req = PrepareRequestMessage::new(
        4,
        0,
        primary,
        service.context().version,
        UInt256::zero(),
        1_500,
        42,
        Vec::new(),
    );
    let mut req_payload = ConsensusPayload::new(
        network,
        4,
        primary,
        0,
        ConsensusMessageType::PrepareRequest,
        req.serialize(),
    );
    sign_payload(&service, &mut req_payload, &keys[primary as usize]);
    let err = service.process_message(req_payload);
    assert!(matches!(
        err,
        Err(crate::ConsensusError::ChannelSendError(_))
    ));
    assert!(service.prepare_response_pending);
    assert!(!service.context().prepare_responses.contains_key(&1));

    // Draining lets the next timer tick retry PrepareResponse before timing out.
    while rx.try_recv().is_ok() {}
    service.on_timer_tick(1_500).unwrap();
    assert!(!service.prepare_response_pending);
    assert!(service.context().prepare_responses.contains_key(&1));
    assert!(matches!(
        rx.try_recv(),
        Ok(ConsensusEvent::BroadcastMessage(p)) if p.message_type == ConsensusMessageType::PrepareResponse
    ));

    // Non-empty proposal via on_transactions_received recovers identically.
    let (tx2, mut rx2) = mpsc::channel(1);
    let mut svc2 =
        ConsensusService::new(network, validators, Some(1), keys[1].to_vec(), tx2.clone());
    svc2.start(4, 1_000, UInt256::zero(), 0).unwrap();
    let tx_hash = UInt256::from([0x55; 32]);
    let req2 = PrepareRequestMessage::new(
        4,
        0,
        primary,
        svc2.context().version,
        UInt256::zero(),
        1_500,
        99,
        vec![tx_hash],
    );
    let mut req2_payload = ConsensusPayload::new(
        network,
        4,
        primary,
        0,
        ConsensusMessageType::PrepareRequest,
        req2.serialize(),
    );
    sign_payload(&svc2, &mut req2_payload, &keys[primary as usize]);
    svc2.process_message(req2_payload).unwrap();
    tx2.try_send(ConsensusEvent::RequestTransactions {
        block_index: 0,
        max_count: 0,
    })
    .unwrap();
    let err2 = svc2.on_transactions_received(vec![tx_hash]);
    assert!(matches!(
        err2,
        Err(crate::ConsensusError::ChannelSendError(_))
    ));
    assert!(svc2.prepare_response_pending);
    assert!(!svc2.context().prepare_responses.contains_key(&1));

    while rx2.try_recv().is_ok() {}
    svc2.on_timer_tick(1_500).unwrap();
    assert!(!svc2.prepare_response_pending);
    assert!(svc2.context().prepare_responses.contains_key(&1));
    assert!(matches!(
        rx2.try_recv(),
        Ok(ConsensusEvent::BroadcastMessage(p)) if p.message_type == ConsensusMessageType::PrepareResponse
    ));
}

#[tokio::test]
async fn test_pending_commit_sig_blocks_vc() {
    use crate::{ConsensusError, ConsensusResult, ConsensusSignContext, ConsensusSigner};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    struct FlakyCommitSigner {
        key: [u8; 32],
        block_calls: AtomicUsize,
        fail_env: AtomicBool,
    }
    impl ConsensusSigner for FlakyCommitSigner {
        fn can_sign(&self, _hash: &neo_primitives::UInt160) -> bool {
            true
        }
        fn sign(
            &self,
            data: &[u8],
            _hash: &neo_primitives::UInt160,
            ctx: &ConsensusSignContext,
        ) -> ConsensusResult<Vec<u8>> {
            if ctx.commit_block_hash {
                self.block_calls.fetch_add(1, Ordering::SeqCst);
            } else if ctx.message_type == ConsensusMessageType::Commit
                && self.fail_env.load(Ordering::SeqCst)
            {
                return Err(ConsensusError::state_error("transient step2 error"));
            }
            let sig = neo_cryptography::Secp256r1Crypto::sign_prehash(
                &neo_cryptography::Crypto::sha256(data),
                &self.key,
            )
            .unwrap();
            Ok(sig.to_vec())
        }
    }

    let network = 0x4E454F;
    let (validators, keys) = create_validators_with_keys(4);
    let (tx, mut rx) = mpsc::channel(16);
    let signer = Arc::new(FlakyCommitSigner {
        key: keys[0],
        block_calls: AtomicUsize::new(0),
        fail_env: AtomicBool::new(true),
    });
    let mut service = ConsensusService::new(network, validators, Some(0), Vec::new(), tx);
    service.set_signer(Some(signer.clone()));
    service.start(4, 1_000, UInt256::zero(), 0).unwrap();

    // PrepareRequest with empty txs from primary 0, then 2 PrepareResponses from 1 and 2.
    let req = PrepareRequestMessage::new(
        4,
        0,
        0,
        service.context().version,
        UInt256::zero(),
        1_500,
        7,
        Vec::new(),
    );
    let mut req_payload = ConsensusPayload::new(
        network,
        4,
        0,
        0,
        ConsensusMessageType::PrepareRequest,
        req.serialize(),
    );
    sign_payload(&service, &mut req_payload, &keys[0]);
    let prep_hash = service.dbft_payload_hash(&req_payload).unwrap();
    service.context.prepare_request_received = true;
    service.context.preparation_hash = Some(prep_hash);
    service.context.proposed_block_hash = Some(compute_header_hash(
        service.context.version,
        UInt256::zero(),
        compute_merkle_root(&[]),
        1_500,
        7,
        4,
        0,
        service.context.next_consensus_address(),
    ));
    service.context.mark_transactions_available();
    for idx in 1..=2u8 {
        let resp = PrepareResponseMessage::new(4, 0, idx, prep_hash);
        let mut resp_payload = ConsensusPayload::new(
            network,
            4,
            idx,
            0,
            ConsensusMessageType::PrepareResponse,
            resp.serialize(),
        );
        sign_payload(&service, &mut resp_payload, &keys[idx as usize]);
        let res = service.process_message(resp_payload);
        if idx == 2 {
            assert!(res.is_err());
        } else {
            res.unwrap();
        }
    }
    assert!(service.commit_pending);
    assert!(service.context().pending_commit_block_sig.is_some());
    assert_eq!(signer.block_calls.load(Ordering::SeqCst), 1);

    // request_change_view and incoming ChangeView quorum must NOT advance view.
    service
        .request_change_view(ChangeViewReason::Timeout, 20_000)
        .unwrap();
    for idx in 1..=3u8 {
        let cv = ChangeViewMessage::new(4, 0, idx, 20_000, ChangeViewReason::Timeout);
        let mut cv_payload = ConsensusPayload::new(
            network,
            4,
            idx,
            0,
            ConsensusMessageType::ChangeView,
            cv.serialize(),
        );
        sign_payload(&service, &mut cv_payload, &keys[idx as usize]);
        service.process_message(cv_payload).unwrap();
    }
    assert_eq!(service.context().view_number, 0);
    // Timeout tick while signer still fails must stay in view 0 and keep sig.
    assert!(service.on_timer_tick(25_000).is_err());
    assert_eq!(service.context().view_number, 0);
    assert!(service.context().pending_commit_block_sig.is_some());

    // Once signer recovers, timer tick retries Commit reusing the cached sig.
    signer.fail_env.store(false, Ordering::SeqCst);
    service.on_timer_tick(26_000).unwrap();
    assert_eq!(signer.block_calls.load(Ordering::SeqCst), 1);
    assert!(!service.commit_pending);
    assert!(service.context().pending_commit_block_sig.is_none());
    assert!(service.context().has_sent_commit());
    let mut saw_commit = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            ConsensusEvent::BroadcastMessage(p) if p.message_type == ConsensusMessageType::Commit
        ) {
            saw_commit = true;
        }
    }
    assert!(saw_commit);
}

#[tokio::test]
async fn test_recovery_skip_post_commit() {
    use crate::messages::{
        CommitPayloadCompact, PreparationPayloadCompact, PrepareRequestMessage,
        PrepareResponseMessage, RecoveryMessage,
    };
    use crate::service::helpers::invocation_script_from_signature;

    let network = 0x4E454F;
    let (validators, keys) = create_validators_with_keys(4);
    let (tx, mut rx) = mpsc::channel(16);
    // Backup validator 3 at block 4, view 0 (primary is 0).
    let mut service = ConsensusService::new(network, validators, Some(3), keys[3].to_vec(), tx);
    service.start(4, 1_000, UInt256::zero(), 0).unwrap();
    assert_eq!(service.context().primary_index(), 0);
    // Pretend validator 3 already sent ChangeView(0 -> 1).
    service
        .context
        .add_change_view(3, 1, ChangeViewReason::Timeout, 2_000)
        .unwrap();

    let req = PrepareRequestMessage::new(
        4,
        0,
        0,
        service.context().version,
        UInt256::zero(),
        1_500,
        12,
        Vec::new(),
    );
    let mut req_payload = ConsensusPayload::new(
        network,
        4,
        0,
        0,
        ConsensusMessageType::PrepareRequest,
        req.serialize(),
    );
    sign_payload(&service, &mut req_payload, &keys[0]);
    let prep_hash = service.dbft_payload_hash(&req_payload).unwrap();
    let block_hash = compute_header_hash(
        service.context().version,
        UInt256::zero(),
        compute_merkle_root(&[]),
        1_500,
        12,
        4,
        0,
        service.context().next_consensus_address(),
    );

    let mut prep_msgs = vec![PreparationPayloadCompact {
        validator_index: 0,
        invocation_script: invocation_script_from_signature(&req_payload.witness),
    }];
    for idx in 1..=2u8 {
        let resp = PrepareResponseMessage::new(4, 0, idx, prep_hash);
        let mut resp_payload = ConsensusPayload::new(
            network,
            4,
            idx,
            0,
            ConsensusMessageType::PrepareResponse,
            resp.serialize(),
        );
        sign_payload(&service, &mut resp_payload, &keys[idx as usize]);
        prep_msgs.push(PreparationPayloadCompact {
            validator_index: idx,
            invocation_script: invocation_script_from_signature(&resp_payload.witness),
        });
    }

    let mut commit_msgs = Vec::new();
    for idx in 0..=2u8 {
        let sig = sign_commit(network, &block_hash, &keys[idx as usize]);
        let cm = CommitMessage::new(4, 0, idx, sig.clone());
        let mut cm_payload = ConsensusPayload::new(
            network,
            4,
            idx,
            0,
            ConsensusMessageType::Commit,
            cm.serialize(),
        );
        sign_payload(&service, &mut cm_payload, &keys[idx as usize]);
        commit_msgs.push(CommitPayloadCompact {
            view_number: 0,
            validator_index: idx,
            signature: sig,
            invocation_script: invocation_script_from_signature(&cm_payload.witness),
        });
    }

    let mut rec = RecoveryMessage::new(4, 0, 0);
    rec.prepare_request_message = Some(req);
    rec.preparation_messages = prep_msgs;
    rec.commit_messages = commit_msgs;
    let mut rec_payload = ConsensusPayload::new(
        network,
        4,
        0,
        0,
        ConsensusMessageType::RecoveryMessage,
        rec.serialize(),
    );
    sign_payload(&service, &mut rec_payload, &keys[0]);
    service.process_message(rec_payload).unwrap();

    assert_eq!(
        service.context().state,
        crate::context::ConsensusState::Committed
    );
    assert!(!service.is_running());
    assert!(!service.finalization_pending);
    assert!(!service.context().commits.contains_key(&3));
    let mut saw_committed = false;
    let mut saw_own_commit = false;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            ConsensusEvent::BlockCommitted { block_index: 4, .. } => saw_committed = true,
            ConsensusEvent::BroadcastMessage(p)
                if p.message_type == ConsensusMessageType::Commit && p.validator_index == 3 =>
            {
                saw_own_commit = true;
            }
            _ => {}
        }
    }
    assert!(saw_committed);
    assert!(!saw_own_commit);
}
