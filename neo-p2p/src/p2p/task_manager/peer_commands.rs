use crate::p2p::{
    NetworkMessage, PeerFault, ProtocolMessage, RemoteNodeCommand,
    payloads::{
        InventoryType, get_block_by_index_payload::GetBlockByIndexPayload, inv_payload::InvPayload,
    },
};
use neo_actors::{ActorRef, ActorRuntimeResult};
use neo_primitives::UInt256;
use tracing::warn;

pub(super) fn send_get_data_groups<I>(
    actor: &ActorRef,
    inventory_type: InventoryType,
    hashes: I,
    failure_message: &'static str,
) where
    I: IntoIterator<Item = UInt256>,
{
    for group in InvPayload::create_group(inventory_type, hashes) {
        if let Err(error) = send_protocol_message(actor, ProtocolMessage::GetData(group)) {
            warn!(
                target: "neo",
                actor = %actor.path(),
                %error,
                "{failure_message}");
        }
    }
}

pub(super) fn send_get_headers(actor: &ActorRef, start_index: u32) -> ActorRuntimeResult<()> {
    let payload = GetBlockByIndexPayload::create(start_index, -1);
    send_protocol_message(actor, ProtocolMessage::GetHeaders(payload))
}

pub(super) fn send_get_blocks_by_index(
    actor: &ActorRef,
    start_index: u32,
    count: i16,
) -> ActorRuntimeResult<()> {
    let payload = GetBlockByIndexPayload::create(start_index, count);
    send_protocol_message(actor, ProtocolMessage::GetBlockByIndex(payload))
}

pub(super) fn send_mempool(actor: &ActorRef) -> ActorRuntimeResult<()> {
    send_protocol_message(actor, ProtocolMessage::Mempool)
}

/// Disconnects a peer. `fault` scores it when the reason is something it did.
pub(super) fn disconnect(
    actor: &ActorRef,
    reason: String,
    fault: Option<PeerFault>,
) -> ActorRuntimeResult<()> {
    actor.tell(RemoteNodeCommand::Disconnect { reason, fault })
}

fn send_protocol_message(actor: &ActorRef, message: ProtocolMessage) -> ActorRuntimeResult<()> {
    actor.tell(RemoteNodeCommand::Send(NetworkMessage::new(message)))
}
