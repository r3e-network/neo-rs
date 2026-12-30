use super::{RemoteNode, lifecycle::HandshakeGateDecision, service_mask};
use crate::p2p::events::{MessageReceivedHandler, NetworkMessageRef};
use crate::p2p::payloads::extensible_payload::ExtensiblePayload;
use crate::p2p::{InventoryType, MessageCommand, MessageFlags, VerifyResult};
use crate::p2p::{
    local_node::RelayInventory,
    messages::{NetworkMessage, ProtocolMessage},
    payloads::{block::Block, ping_payload::PingPayload, transaction::Transaction},
    timeouts,
};
use neo_primitives::{UInt160, WitnessScope};
use neo_protocol::payloads::{Signer, Witness};
use neo_vm::OpCode;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
fn transaction_with_script(script: Vec<u8>) -> Transaction {
    let mut tx = Transaction::new();
    tx.set_version(0);
    tx.set_nonce(0x0102_0304);
    tx.set_system_fee(1);
    tx.set_network_fee(1);
    tx.set_valid_until_block(42);
    tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::NONE)]);
    tx.set_attributes(Vec::new());
    tx.set_script(script);
    tx.set_witnesses(vec![Witness::empty()]);
    tx
}

#[test]
fn service_mask_ignores_capability_types_outside_the_mask() {
    use crate::p2p::payloads::NodeCapability;
    use neo_primitives::NodeCapabilityType;

    // A peer chooses the capability bytes freely; the first message of a
    // connection reaches this code before any policy check.
    let mask = service_mask(&[
        NodeCapability::tcp_server(10333),
        NodeCapability::Unknown {
            ty: NodeCapabilityType::from_byte(64),
            data: Vec::new(),
        },
        NodeCapability::Unknown {
            ty: NodeCapabilityType::from_byte(0xFF),
            data: Vec::new(),
        },
        NodeCapability::Unknown {
            ty: NodeCapabilityType::Extension0,
            data: Vec::new(),
        },
    ]);

    assert_eq!(
        mask,
        1 << u32::from(NodeCapabilityType::TcpServer.to_byte())
    );
}

#[test]
fn timeout_stats_increment() {
    timeouts::reset();
    timeouts::inc_handshake_timeout();
    timeouts::inc_read_timeout();
    timeouts::inc_write_timeout();
    let stats = timeouts::stats();
    assert_eq!(stats.handshake, 1);
    assert_eq!(stats.read, 1);
    assert_eq!(stats.write, 1);
}

#[test]
fn timeout_stats_logged() {
    timeouts::reset();
    timeouts::log_stats();
}

#[test]
fn relay_inventory_hash_rejects_unserializable_transaction() {
    let tx = transaction_with_script(vec![OpCode::NOP.byte(); u16::MAX as usize + 1]);
    let mut inventory = RelayInventory::Transaction(tx);

    assert!(RemoteNode::try_relay_inventory_hash(&mut inventory).is_err());
}

#[test]
fn relay_inventory_hash_matches_valid_transaction_try_hash() {
    let tx = transaction_with_script(vec![OpCode::PUSH1.byte()]);
    let expected = tx.try_hash().expect("hash");
    let mut inventory = RelayInventory::Transaction(tx);

    assert_eq!(
        RemoteNode::try_relay_inventory_hash(&mut inventory).unwrap(),
        expected
    );
}

#[test]
fn relay_inventory_hash_matches_valid_block_try_hash() {
    let block = Block::new();
    let expected = block.try_hash().expect("hash");
    let mut inventory = RelayInventory::Block(Arc::new(block));

    assert_eq!(
        RemoteNode::try_relay_inventory_hash(&mut inventory).unwrap(),
        expected
    );
}

#[test]
fn relay_inventory_hash_rejects_unserializable_extensible_payload() {
    let mut payload = ExtensiblePayload::new();
    payload.category = "x".repeat(33);
    let mut inventory = RelayInventory::Extensible(payload);

    assert!(RemoteNode::try_relay_inventory_hash(&mut inventory).is_err());
}

#[test]
fn relay_inventory_hash_matches_valid_extensible_try_hash() {
    let mut payload = ExtensiblePayload::new();
    payload.category = "oracle".to_string();
    payload.valid_block_start = 1;
    payload.valid_block_end = 2;
    let expected = payload.try_hash().expect("hash");
    let mut inventory = RelayInventory::Extensible(payload);

    assert_eq!(
        RemoteNode::try_relay_inventory_hash(&mut inventory).unwrap(),
        expected
    );
}

#[derive(Default)]
struct TestHandler {
    invocations: AtomicUsize,
}

impl MessageReceivedHandler for TestHandler {
    fn remote_node_message_received_handler(&self, _message: &NetworkMessageRef) -> bool {
        self.invocations.fetch_add(1, Ordering::Relaxed);
        true
    }
}

#[test]
fn register_handler_tracks_subscription() {
    use crate::p2p::local_node::LocalNode;
    use neo_protocol::protocol_settings::ProtocolSettings;

    let node_a = LocalNode::new(Arc::new(ProtocolSettings::default()), 10333, "a".into());
    let node_b = LocalNode::new(Arc::new(ProtocolSettings::default()), 10334, "b".into());
    node_a.reset_message_handlers();

    let handler = Arc::new(TestHandler::default());
    let subscription = node_a.register_message_received_handler(handler.clone());
    assert_eq!(node_a.with_message_handlers(<[_]>::len), 1);
    assert_eq!(node_b.with_message_handlers(<[_]>::len), 0);

    drop(subscription);
    assert_eq!(node_a.with_message_handlers(<[_]>::len), 0);
}

#[test]
fn handler_iteration_allows_unregister_during_callback() {
    use crate::p2p::local_node::LocalNode;
    use neo_protocol::protocol_settings::ProtocolSettings;

    let node = LocalNode::new(Arc::new(ProtocolSettings::default()), 10333, "a".into());
    let handler = Arc::new(TestHandler::default());
    let mut subscription = Some(node.register_message_received_handler(handler));

    let seen = node.with_message_handlers(|handlers| {
        let seen = handlers.len();
        subscription.take().expect("subscription").unregister();
        seen
    });

    assert_eq!(seen, 1);
    assert_eq!(node.with_message_handlers(<[_]>::len), 0);
}

#[test]
fn build_wire_message_reconstructs_flagged_compressed_message_for_handlers() {
    let mut message =
        NetworkMessage::new(ProtocolMessage::Ping(PingPayload::create_with_nonce(7, 77)));
    message.flags = MessageFlags::COMPRESSED;

    let wire = RemoteNode::build_wire_message(&message).expect("wire message");

    assert_eq!(wire.command, MessageCommand::Ping);
    assert!(wire.is_compressed());
    assert_ne!(wire.payload_compressed(), wire.payload());

    match wire.to_protocol_message().expect("ping payload") {
        ProtocolMessage::Ping(payload) => {
            assert_eq!(payload.last_block_index, 7);
            assert_eq!(payload.nonce, 77);
        }
        other => panic!("expected ping payload, got {other:?}"),
    }
}

#[test]
fn handshake_gate_requires_version_first() {
    let version = RemoteNode::handshake_gate_decision(false, false, MessageCommand::Version);
    assert!(matches!(version, HandshakeGateDecision::AcceptVersion));

    let verack = RemoteNode::handshake_gate_decision(false, false, MessageCommand::Verack);
    assert!(matches!(verack, HandshakeGateDecision::Reject(_)));

    let ping = RemoteNode::handshake_gate_decision(false, false, MessageCommand::Ping);
    assert!(matches!(ping, HandshakeGateDecision::Reject(_)));
}

#[test]
fn handshake_gate_requires_verack_after_version() {
    let verack = RemoteNode::handshake_gate_decision(true, false, MessageCommand::Verack);
    assert!(matches!(verack, HandshakeGateDecision::AcceptVerack));

    let ping = RemoteNode::handshake_gate_decision(true, false, MessageCommand::Ping);
    assert!(matches!(ping, HandshakeGateDecision::Reject(_)));
}

#[test]
fn handshake_gate_rejects_duplicate_handshake_messages_after_completion() {
    let version = RemoteNode::handshake_gate_decision(true, true, MessageCommand::Version);
    assert!(matches!(version, HandshakeGateDecision::Reject(_)));

    let verack = RemoteNode::handshake_gate_decision(true, true, MessageCommand::Verack);
    assert!(matches!(verack, HandshakeGateDecision::Reject(_)));

    let ping = RemoteNode::handshake_gate_decision(true, true, MessageCommand::Ping);
    assert!(matches!(ping, HandshakeGateDecision::AcceptProtocol));
}

#[test]
fn relay_fault_scores_blocks_rejected_on_their_content() {
    use super::{PeerFault, relay_fault};

    for result in [
        VerifyResult::Invalid,
        VerifyResult::InvalidScript,
        VerifyResult::InvalidAttribute,
        VerifyResult::InvalidSignature,
        VerifyResult::OverSize,
        VerifyResult::PolicyFail,
    ] {
        assert_eq!(
            relay_fault(InventoryType::Block, result),
            Some(PeerFault::InvalidBlock),
            "{result:?}"
        );
    }
}

#[test]
fn relay_contribution_credits_only_a_block_that_passed() {
    use super::{PeerContribution, relay_contribution};

    assert_eq!(
        relay_contribution(InventoryType::Block, VerifyResult::Succeed),
        Some(PeerContribution::ValidBlock)
    );
    for result in [
        VerifyResult::AlreadyExists,
        VerifyResult::AlreadyInPool,
        VerifyResult::UnableToVerify,
        VerifyResult::Invalid,
        VerifyResult::LocalFailure,
    ] {
        assert_eq!(
            relay_contribution(InventoryType::Block, result),
            None,
            "{result:?}"
        );
    }
    assert_eq!(
        relay_contribution(InventoryType::Transaction, VerifyResult::Succeed),
        None
    );
    assert_eq!(
        relay_contribution(InventoryType::Extensible, VerifyResult::Succeed),
        None
    );
}

#[test]
fn relay_fault_ignores_neutral_verdicts_and_non_blocks() {
    use super::relay_fault;

    for result in [
        VerifyResult::Succeed,
        VerifyResult::AlreadyExists,
        VerifyResult::AlreadyInPool,
        VerifyResult::OutOfMemory,
        VerifyResult::UnableToVerify,
        VerifyResult::Expired,
        VerifyResult::NotYetValid,
        VerifyResult::HasConflicts,
        VerifyResult::Unknown,
        VerifyResult::LocalFailure,
    ] {
        assert_eq!(
            relay_fault(InventoryType::Block, result),
            None,
            "{result:?}"
        );
    }

    assert_eq!(
        relay_fault(InventoryType::Transaction, VerifyResult::Invalid),
        None
    );
    // Extensible payloads must not score/disconnect peers (C# TaskManager only disconnects on invalid Block).
    assert_eq!(
        relay_fault(InventoryType::Extensible, VerifyResult::Invalid),
        None
    );
}

#[test]
fn rejected_tx_and_extensible_relay_outcomes_release_known_hash() {
    use super::should_forget_rejected_relay_hash;

    for inv_type in [InventoryType::Transaction, InventoryType::Extensible] {
        for accepted_or_dup in [
            VerifyResult::Succeed,
            VerifyResult::AlreadyExists,
            VerifyResult::AlreadyInPool,
        ] {
            assert!(!should_forget_rejected_relay_hash(
                inv_type,
                accepted_or_dup
            ));
        }
        for rejected in [
            VerifyResult::Invalid,
            VerifyResult::InvalidScript,
            VerifyResult::OutOfMemory,
            VerifyResult::UnableToVerify,
            VerifyResult::Expired,
            VerifyResult::InsufficientFunds,
        ] {
            assert!(should_forget_rejected_relay_hash(inv_type, rejected));
        }
    }
    // Blocks with non-duplicate rejections (e.g., tampered witness or OOM/local failure)
    // must also be forgotten so TaskManager can re-request the legitimate block.
    for accepted_or_dup in [
        VerifyResult::Succeed,
        VerifyResult::AlreadyExists,
        VerifyResult::AlreadyInPool,
    ] {
        assert!(!should_forget_rejected_relay_hash(
            InventoryType::Block,
            accepted_or_dup
        ));
    }
    for rejected in [
        VerifyResult::Invalid,
        VerifyResult::OutOfMemory,
        VerifyResult::LocalFailure,
    ] {
        assert!(should_forget_rejected_relay_hash(
            InventoryType::Block,
            rejected
        ));
    }
    assert!(!should_forget_rejected_relay_hash(
        InventoryType::Block,
        VerifyResult::UnableToVerify
    ));
}

#[test]
fn inbound_queue_account_enforces_peer_and_global_caps_and_releases_on_drop() {
    use super::{InboundQueueAccount, MAX_GLOBAL_INBOUND_QUEUED_BYTES, MAX_INBOUND_QUEUED_BYTES};
    use crate::p2p::local_node::LocalNode;
    use neo_protocol::protocol_settings::ProtocolSettings;

    assert_eq!(MAX_INBOUND_QUEUED_BYTES, 8 * 1024 * 1024);
    assert_eq!(MAX_GLOBAL_INBOUND_QUEUED_BYTES, 256 * 1024 * 1024);

    let node_a = LocalNode::new(Arc::new(ProtocolSettings::default()), 10333, "a".into());
    let node_b = LocalNode::new(Arc::new(ProtocolSettings::default()), 10334, "b".into());
    let (global_a, notify_a) = node_a.inbound_budget();
    let (global_b, notify_b) = node_b.inbound_budget();

    // Per-peer cap: allows 8 MiB, rejects extra while occupied, allows single >8 MiB when idle.
    let peer_a1 = InboundQueueAccount::new(Arc::clone(&global_a), Arc::clone(&notify_a));
    assert!(peer_a1.try_reserve(MAX_INBOUND_QUEUED_BYTES));
    assert!(!peer_a1.try_reserve(1));
    peer_a1.release(MAX_INBOUND_QUEUED_BYTES);
    assert!(peer_a1.try_reserve(MAX_INBOUND_QUEUED_BYTES + 1024));
    assert!(!peer_a1.try_reserve(1));
    assert_eq!(
        global_a.load(Ordering::Acquire),
        MAX_INBOUND_QUEUED_BYTES + 1024
    );

    // Dropping an account with unread bytes returns exact leftover bytes to global_a.
    drop(peer_a1);
    assert_eq!(global_a.load(Ordering::Acquire), 0);

    // Global cap blocks another peer on node_a without affecting isolated node_b.
    let peer_a2 = InboundQueueAccount::new(Arc::clone(&global_a), Arc::clone(&notify_a));
    global_a.store(MAX_GLOBAL_INBOUND_QUEUED_BYTES - 512, Ordering::Release);
    assert!(peer_a2.try_reserve(512));
    assert!(!peer_a2.try_reserve(1));

    let peer_b1 = InboundQueueAccount::new(Arc::clone(&global_b), Arc::clone(&notify_b));
    assert!(peer_b1.try_reserve(MAX_INBOUND_QUEUED_BYTES));
    drop(peer_a2);
    assert_eq!(
        global_a.load(Ordering::Acquire),
        MAX_GLOBAL_INBOUND_QUEUED_BYTES - 512
    );
    drop(peer_b1);
    assert_eq!(global_b.load(Ordering::Acquire), 0);
}
