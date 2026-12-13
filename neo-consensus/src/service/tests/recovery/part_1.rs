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
async fn recovery_request_broadcasts_recovery_message() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(2), keys[2].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();

    let msg = RecoveryRequestMessage::new(0, 0, 1, 1_234);
    let mut payload = ConsensusPayload::new(
        network,
        0,
        1,
        0,
        ConsensusMessageType::RecoveryRequest,
        msg.serialize(),
    );
    sign_payload(&service, &mut payload, &keys[1]);

    service.process_message(payload).unwrap();

    let mut recovery_sent = None;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BroadcastMessage(payload) = event
            && payload.message_type == ConsensusMessageType::RecoveryMessage
        {
            recovery_sent = Some(payload);
            break;
        }
    }

    assert!(recovery_sent.is_some());
}

#[tokio::test]
async fn recovery_request_ignored_by_non_selected_validator() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();

    let msg = RecoveryRequestMessage::new(0, 0, 1, 1_234);
    let mut payload = ConsensusPayload::new(
        network,
        0,
        1,
        0,
        ConsensusMessageType::RecoveryRequest,
        msg.serialize(),
    );
    sign_payload(&service, &mut payload, &keys[1]);

    service.process_message(payload).unwrap();

    let mut recovery_sent = false;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BroadcastMessage(payload) = event
            && payload.message_type == ConsensusMessageType::RecoveryMessage
        {
            recovery_sent = true;
            break;
        }
    }

    assert!(!recovery_sent);
}

#[tokio::test]
async fn recovery_request_responds_when_commit_sent() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();
    service.context.proposed_block_hash = Some(UInt256::from([0x42; 32]));
    service
        .context
        .add_commit(0, 0, vec![0u8; 64])
        .expect("commit");

    let msg = RecoveryRequestMessage::new(0, 0, 1, 1_234);
    let mut payload = ConsensusPayload::new(
        network,
        0,
        1,
        0,
        ConsensusMessageType::RecoveryRequest,
        msg.serialize(),
    );
    sign_payload(&service, &mut payload, &keys[1]);

    service.process_message(payload).unwrap();

    let mut recovery_sent = None;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BroadcastMessage(payload) = event
            && payload.message_type == ConsensusMessageType::RecoveryMessage
        {
            recovery_sent = Some(payload);
            break;
        }
    }

    let recovery_payload = recovery_sent.expect("recovery response");
    let permit = recovery_payload
        .commit_persistence
        .expect("RecoveryMessage carrying the local Commit must carry a persistence permit");
    assert!(permit.validate().is_ok());
    assert!(permit.covers_commit(0, 0, 0, &[0u8; 64]));
}

#[tokio::test]
async fn recovery_message_change_view_triggers_view_change() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();

    let build_change_view = |validator_index: u8, timestamp: u64, key: &[u8; 32]| {
        let msg =
            ChangeViewMessage::new(0, 0, validator_index, timestamp, ChangeViewReason::Timeout);
        let mut payload = ConsensusPayload::new(
            network,
            0,
            validator_index,
            0,
            ConsensusMessageType::ChangeView,
            msg.serialize(),
        );
        sign_payload(&service, &mut payload, key);
        ChangeViewPayloadCompact {
            validator_index,
            original_view_number: 0,
            timestamp,
            invocation_script: invocation_script(&payload.witness),
        }
    };

    let mut recovery = RecoveryMessage::new(0, 1, 1);
    recovery.change_view_messages = vec![
        build_change_view(1, 1_100, &keys[1]),
        build_change_view(2, 1_200, &keys[2]),
        build_change_view(3, 1_300, &keys[3]),
    ];

    let mut payload = ConsensusPayload::new(
        network,
        0,
        1,
        1,
        ConsensusMessageType::RecoveryMessage,
        recovery.serialize(),
    );
    sign_payload(&service, &mut payload, &keys[1]);

    service.process_message(payload).unwrap();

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
}

#[tokio::test]
async fn off_view_commit_does_not_block_current_view_commit() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();
    service.context.proposed_block_hash = Some(UInt256::from([0x55; 32]));
    let off_view_sig = sign_commit(network, &UInt256::from([0x55; 32]), &keys[1]);
    let mut off_view = ConsensusPayload::new(
        network,
        0,
        1,
        1,
        ConsensusMessageType::Commit,
        CommitMessage::new(0, 1, 1, off_view_sig).serialize(),
    );
    sign_payload(&service, &mut off_view, &keys[1]);
    service.process_message(off_view).unwrap();
    // C# OnCommitReceived stores future-view Commit payloads in CommitPayloads
    // for view-1 reconciliation/recovery, without counting them toward view 0.
    assert!(service.context().commits.contains_key(&1));
    assert_eq!(service.context().commit_view_numbers.get(&1), Some(&1));

    let current_sig = sign_commit(network, &UInt256::from([0x55; 32]), &keys[2]);
    let mut current = ConsensusPayload::new(
        network,
        0,
        2,
        0,
        ConsensusMessageType::Commit,
        CommitMessage::new(0, 0, 2, current_sig).serialize(),
    );
    sign_payload(&service, &mut current, &keys[2]);
    service.process_message(current).unwrap();
    assert!(service.context().commits.contains_key(&2));
    assert!(!service.context().commits.contains_key(&0));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn recovery_message_commits_for_other_view_do_not_commit_block() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();

    let mut recovery = RecoveryMessage::new(0, 0, 1);
    let mut commit_messages = Vec::new();
    for (validator_index, key) in keys.iter().take(3).enumerate() {
        let signature = vec![0u8; 64];
        let mut payload = ConsensusPayload::new(
            network,
            0,
            validator_index as u8,
            1,
            ConsensusMessageType::Commit,
            CommitMessage::new(0, 1, validator_index as u8, signature.clone()).serialize(),
        );
        sign_payload(&service, &mut payload, key);
        commit_messages.push(CommitPayloadCompact {
            view_number: 1,
            validator_index: validator_index as u8,
            signature,
            invocation_script: invocation_script(&payload.witness),
        });
    }
    recovery.commit_messages = commit_messages;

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

    let mut committed = None;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BlockCommitted { block_index, .. } = event {
            committed = Some(block_index);
            break;
        }
    }

    assert!(committed.is_none());
    // Higher-view commits (`commit.view_number > context.view_number`) are
    // retained in `commits` for recovery evidence (C# parity) without
    // counting toward current-view quorum or triggering a commit.
    assert_eq!(service.context().commits.len(), 3);
    assert!(!service.context().has_enough_commits());
}

#[tokio::test]
async fn recovery_message_past_view_commits_preserved_as_evidence_without_committing() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();

    // Advance the round to view 1 via a M-of-N ChangeView quorum.
    for (validator_index, key) in keys.iter().take(3).enumerate() {
        let mut cv = ConsensusPayload::new(
            network,
            0,
            validator_index as u8,
            0,
            ConsensusMessageType::ChangeView,
            ChangeViewMessage::new(
                0,
                0,
                validator_index as u8,
                2_000,
                ChangeViewReason::Timeout,
            )
            .serialize(),
        );
        sign_payload(&service, &mut cv, key);
        service.process_message(cv).unwrap();
    }
    assert_eq!(service.context().view_number, 1);

    // Send a view-1 RecoveryMessage containing view-0 commits (<= current view).
    let mut recovery = RecoveryMessage::new(0, 1, 1);
    let mut commit_messages = Vec::new();
    for (validator_index, key) in keys.iter().take(3).enumerate() {
        let signature = vec![0u8; 64];
        let mut payload = ConsensusPayload::new(
            network,
            0,
            validator_index as u8,
            0,
            ConsensusMessageType::Commit,
            CommitMessage::new(0, 0, validator_index as u8, signature.clone()).serialize(),
        );
        sign_payload(&service, &mut payload, key);
        commit_messages.push(CommitPayloadCompact {
            view_number: 0,
            validator_index: validator_index as u8,
            signature,
            invocation_script: invocation_script(&payload.witness),
        });
    }
    recovery.commit_messages = commit_messages;

    let mut payload = ConsensusPayload::new(
        network,
        0,
        1,
        1,
        ConsensusMessageType::RecoveryMessage,
        recovery.serialize(),
    );
    sign_payload(&service, &mut payload, &keys[1]);

    service.process_message(payload).unwrap();

    let mut committed = None;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BlockCommitted { block_index, .. } = event {
            committed = Some(block_index);
            break;
        }
    }

    assert!(committed.is_none());
    // Earlier-view commits recovered into a higher view ARE stored as recovery
    // evidence, while `has_enough_commits()` excludes them from view-1 quorum.
    assert!(!service.context().commits.is_empty());
    assert!(!service.context().has_enough_commits());
}

#[tokio::test]
async fn recovery_message_rejects_duplicate_compact_validators_and_clears_flag() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();
    let mut recovery = RecoveryMessage::new(0, 0, 1);
    recovery.preparation_hash = Some(UInt256::zero());
    recovery.preparation_messages = vec![
        PreparationPayloadCompact {
            validator_index: 1,
            invocation_script: invocation_script(&[0xAB; 64]),
        },
        PreparationPayloadCompact {
            validator_index: 1,
            invocation_script: invocation_script(&[0xAC; 64]),
        },
    ];
    let mut payload = ConsensusPayload::new(
        network,
        0,
        1,
        0,
        ConsensusMessageType::RecoveryMessage,
        recovery.serialize(),
    );
    sign_payload(&service, &mut payload, &keys[1]);

    let result = service.process_message(payload);
    assert!(matches!(
        result,
        Err(crate::ConsensusError::DuplicateValidator(1))
    ));
    assert!(!service.is_recovering());
}

#[tokio::test]
async fn recovery_message_ignores_invalid_prepare_request_signature() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();

    let prepare_request =
        PrepareRequestMessage::new(0, 0, 0, 0, UInt256::zero(), 1_000, 7, Vec::new());

    let mut bad_payload = ConsensusPayload::new(
        network,
        0,
        0,
        0,
        ConsensusMessageType::PrepareRequest,
        prepare_request.serialize(),
    );
    sign_payload(&service, &mut bad_payload, &keys[1]);

    let mut recovery = RecoveryMessage::new(0, 0, 1);
    recovery.prepare_request_message = Some(prepare_request);
    recovery.preparation_messages = vec![PreparationPayloadCompact {
        validator_index: 0,
        invocation_script: invocation_script(&bad_payload.witness),
    }];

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

    assert!(!service.context().prepare_request_received);
    assert!(service.context().prepare_responses.is_empty());
    assert!(service.context().proposed_tx_hashes.is_empty());
}

#[tokio::test]
async fn recovery_message_ignores_invalid_prepare_response_signature() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();

    let mut recovery = RecoveryMessage::new(0, 0, 1);
    recovery.preparation_hash = Some(UInt256::zero());
    recovery.preparation_messages = vec![PreparationPayloadCompact {
        validator_index: 1,
        invocation_script: invocation_script(&[0xAB; 64]),
    }];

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

    assert!(service.context().prepare_responses.is_empty());
}

#[tokio::test]
async fn recovery_message_ignores_invalid_commit_signature() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();
    service.on_transactions_received(Vec::new()).unwrap();

    let mut recovery = RecoveryMessage::new(0, 0, 1);
    recovery.commit_messages = vec![
        CommitPayloadCompact {
            view_number: 0,
            validator_index: 0,
            signature: vec![0x42; 64],
            invocation_script: invocation_script(&[0xAA; 64]),
        },
        CommitPayloadCompact {
            view_number: 0,
            validator_index: 1,
            signature: vec![0x42; 64],
            invocation_script: invocation_script(&[0xAA; 64]),
        },
        CommitPayloadCompact {
            view_number: 0,
            validator_index: 2,
            signature: vec![0x42; 64],
            invocation_script: invocation_script(&[0xAA; 64]),
        },
    ];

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

    let mut committed = None;
    while let Ok(event) = rx.try_recv() {
        if let ConsensusEvent::BlockCommitted { block_index, .. } = event {
            committed = Some(block_index);
            break;
        }
    }

    assert!(committed.is_none());
    assert!(service.context().commits.is_empty());
}

#[tokio::test]
async fn recovery_message_ignores_prepare_response_with_mismatched_hash() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();

    let mut recovery = RecoveryMessage::new(0, 0, 1);
    recovery.preparation_hash = Some(UInt256::from_bytes(&[0xAA; 32]).expect("hash"));

    let mut prep_payload = ConsensusPayload::new(
        network,
        0,
        1,
        0,
        ConsensusMessageType::PrepareResponse,
        PrepareResponseMessage::new(0, 0, 1, UInt256::zero()).serialize(),
    );
    sign_payload(&service, &mut prep_payload, &keys[1]);

    recovery.preparation_messages = vec![PreparationPayloadCompact {
        validator_index: 1,
        invocation_script: invocation_script(&prep_payload.witness),
    }];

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

    assert!(service.context().prepare_responses.is_empty());
}

#[tokio::test]
async fn recovery_message_with_commits_triggers_block_commit() {
    let network = 0x4E454F;
    let (tx, mut rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    service.start(0, 1_000, UInt256::zero(), 0).unwrap();

    let prepare_request =
        PrepareRequestMessage::new(0, 0, 0, 0, UInt256::zero(), 1_000, 7, Vec::new());

    let mut prepare_payload = ConsensusPayload::new(
        network,
        0,
        0,
        0,
        ConsensusMessageType::PrepareRequest,
        prepare_request.serialize(),
    );
    sign_payload(&service, &mut prepare_payload, &keys[0]);

    let merkle_root = compute_merkle_root(&prepare_request.transaction_hashes);
    let next_consensus = compute_next_consensus_address(&service.context().validators);
    let block_hash = compute_header_hash(
        prepare_request.version,
        prepare_request.prev_hash,
        merkle_root,
        prepare_request.timestamp,
        prepare_request.nonce,
        prepare_request.block_index,
        service.context().primary_index(),
        next_consensus,
    );

    let mut recovery = RecoveryMessage::new(0, 0, 1);
    recovery.prepare_request_message = Some(prepare_request);
    recovery.preparation_messages = vec![PreparationPayloadCompact {
        validator_index: 0,
        invocation_script: invocation_script(&prepare_payload.witness),
    }];
    recovery.commit_messages = vec![
        {
            let signature = sign_commit(network, &block_hash, &keys[0]);
            let mut payload = ConsensusPayload::new(
                network,
                0,
                0,
                0,
                ConsensusMessageType::Commit,
                CommitMessage::new(0, 0, 0, signature.clone()).serialize(),
            );
            sign_payload(&service, &mut payload, &keys[0]);
            CommitPayloadCompact {
                view_number: 0,
                validator_index: 0,
                signature,
                invocation_script: invocation_script(&payload.witness),
            }
        },
        {
            let signature = sign_commit(network, &block_hash, &keys[1]);
            let mut payload = ConsensusPayload::new(
                network,
                0,
                1,
                0,
                ConsensusMessageType::Commit,
                CommitMessage::new(0, 0, 1, signature.clone()).serialize(),
            );
            sign_payload(&service, &mut payload, &keys[1]);
            CommitPayloadCompact {
                view_number: 0,
                validator_index: 1,
                signature,
                invocation_script: invocation_script(&payload.witness),
            }
        },
        {
            let signature = sign_commit(network, &block_hash, &keys[2]);
            let mut payload = ConsensusPayload::new(
                network,
                0,
                2,
                0,
                ConsensusMessageType::Commit,
                CommitMessage::new(0, 0, 2, signature.clone()).serialize(),
            );
            sign_payload(&service, &mut payload, &keys[2]);
            CommitPayloadCompact {
                view_number: 0,
                validator_index: 2,
                signature,
                invocation_script: invocation_script(&payload.witness),
            }
        },
    ];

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
async fn recovery_response_includes_compact_payloads() {
    let network = 0x4E454F;
    let (tx, _rx) = mpsc::channel(100);
    let (validators, keys) = create_validators_with_keys(4);
    let mut service = ConsensusService::new(network, validators, Some(0), keys[0].to_vec(), tx);

    // Block 1 view 1 has primary index `(1 + 4 - 1) % 4 == 0`.
    service.start(1, 1_000, UInt256::zero(), 0).unwrap();

    service
        .context
        .add_change_view(1, 1, ChangeViewReason::Timeout, 1_111)
        .unwrap();
    service
        .context
        .change_view_invocations
        .insert(1, invocation_script(&[0xAA; 64]));
    service.context.reset_for_new_view(1, 1_500);

    service.context.prepare_request_received = true;
    service.context.version = 0;
    service.context.prev_hash = UInt256::zero();
    service.context.proposed_timestamp = 2_222;
    service.context.nonce = 7;
    service.context.proposed_tx_hashes = vec![UInt256::from([0x01; 32])];
    service.context.prepare_request_invocation = Some(invocation_script(&[0xBB; 64]));

    service
        .context
        .add_prepare_response(
            2,
            invocation_script(&[0xCC; 64]),
            Some(UInt256::from([0x10; 32])),
        )
        .unwrap();

    service.context.add_commit(0, 1, vec![0x11; 64]).unwrap();
    service
        .context
        .commit_invocations
        .insert(0, invocation_script(&[0x12; 64]));
    service.context.add_commit(3, 1, vec![0xDD; 64]).unwrap();
    service
        .context
        .commit_invocations
        .insert(3, invocation_script(&[0xEE; 64]));

    let recovery = service.build_recovery_message().unwrap();

    assert!(recovery.prepare_request_message.is_some());
    let change_view = recovery
        .change_view_messages
        .iter()
        .find(|msg| msg.validator_index == 1)
        .expect("change view");
    assert_eq!(change_view.original_view_number, 0);
    assert_eq!(change_view.timestamp, 1_111);
    assert_eq!(
        change_view.invocation_script,
        invocation_script(&[0xAA; 64])
    );

    assert!(
        recovery
            .preparation_messages
            .iter()
            .any(|msg| msg.validator_index == 0)
    );
    assert!(
        recovery
            .preparation_messages
            .iter()
            .any(|msg| msg.validator_index == 2)
    );

    let commit = recovery
        .commit_messages
        .iter()
        .find(|msg| msg.validator_index == 3)
        .expect("commit");
    assert_eq!(commit.signature, vec![0xDD; 64]);
    assert_eq!(commit.invocation_script, invocation_script(&[0xEE; 64]));
}
