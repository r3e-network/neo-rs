use crate::p2p::{
    ChannelResult, NetworkMessage, PeerFault, PeerRef, ProtocolMessage, RemoteNodeCommand,
    payloads::{
        InventoryType, get_block_by_index_payload::GetBlockByIndexPayload, inv_payload::InvPayload,
    },
};
use neo_primitives::UInt256;
use tracing::warn;

pub(super) fn send_get_data_groups<I>(
    peer: &PeerRef,
    inventory_type: InventoryType,
    hashes: I,
    failure_message: &'static str,
) where
    I: IntoIterator<Item = UInt256>,
{
    for group in InvPayload::create_group(inventory_type, hashes) {
        if let Err(error) = send_protocol_message(peer, ProtocolMessage::GetData(group)) {
            warn!(
                target: "neo",
                peer = %peer.id(),
                %error,
                "{failure_message}");
        }
    }
}

pub(super) fn send_get_headers(peer: &PeerRef, start_index: u32) -> ChannelResult<()> {
    let payload = GetBlockByIndexPayload::create(start_index, -1);
    send_protocol_message(peer, ProtocolMessage::GetHeaders(payload))
}

pub(super) fn send_get_blocks_by_index(
    peer: &PeerRef,
    start_index: u32,
    count: i16,
) -> ChannelResult<()> {
    let payload = GetBlockByIndexPayload::create(start_index, count);
    send_protocol_message(peer, ProtocolMessage::GetBlockByIndex(payload))
}

pub(super) fn send_mempool(peer: &PeerRef) -> ChannelResult<()> {
    send_protocol_message(peer, ProtocolMessage::Mempool)
}

/// Disconnects a peer. `fault` scores it when the reason is something it did.
pub(super) fn disconnect(
    peer: &PeerRef,
    reason: String,
    fault: Option<PeerFault>,
) -> ChannelResult<()> {
    peer.try_send(RemoteNodeCommand::Disconnect { reason, fault })
}

/// Allows one repeated delivery of `hash` by `peer` after cache eviction.
pub(super) fn expect_repeat(peer: &PeerRef, hash: UInt256) -> ChannelResult<()> {
    peer.try_send(RemoteNodeCommand::ExpectRepeat { hash })
}

fn send_protocol_message(peer: &PeerRef, message: ProtocolMessage) -> ChannelResult<()> {
    peer.try_send(RemoteNodeCommand::Send(NetworkMessage::new(message)))
}
