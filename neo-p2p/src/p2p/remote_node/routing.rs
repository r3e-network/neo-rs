//! Protocol routing and wire message helpers for `RemoteNode`.
use super::RemoteNode;
use crate::p2p::messages::{NetworkMessage, ProtocolMessage};
use crate::p2p::payloads::addr_payload::{AddrPayload, MAX_COUNT_TO_SEND};
use crate::p2p::{ChannelResult, LocalNodeHandle, PeerRef};
use rand::{seq::IteratorRandom, thread_rng};
use tracing::trace;
impl RemoteNode {
    pub(super) async fn forward_protocol(
        &mut self,
        message: NetworkMessage,
        self_ref: &PeerRef,
        parent: &LocalNodeHandle,
    ) -> ChannelResult<()> {
        if !self.handshake_complete {
            trace!(target: "neo", command = ?message.command(), "dropping protocol message prior to handshake");
            return Ok(());
        }
        match message.payload {
            ProtocolMessage::Ping(payload) => self.on_ping(&payload, self_ref).await,
            ProtocolMessage::Pong(payload) => {
                self.on_pong(&payload, self_ref);
                Ok(())
            }
            ProtocolMessage::Inv(payload) => {
                self.on_inv(&payload, self_ref);
                Ok(())
            }
            ProtocolMessage::Transaction(tx) => self.on_transaction(tx, self_ref).await,
            ProtocolMessage::Block(block) => self.on_block(block, self_ref).await,
            ProtocolMessage::Extensible(payload) => self.on_extensible(payload, self_ref).await,
            ProtocolMessage::GetBlocks(payload) => self.on_get_blocks(payload).await,
            ProtocolMessage::GetBlockByIndex(payload) => self.on_get_block_by_index(payload).await,
            ProtocolMessage::GetHeaders(payload) => self.on_get_headers(payload).await,
            ProtocolMessage::Headers(payload) => {
                self.on_headers(payload, self_ref).await;
                Ok(())
            }
            ProtocolMessage::Addr(payload) => {
                self.on_addr(payload, parent);
                Ok(())
            }
            ProtocolMessage::Mempool => self.on_mempool().await,
            ProtocolMessage::GetData(payload) => self.on_get_data(&payload).await,
            ProtocolMessage::FilterLoad(payload) => {
                self.on_filter_load(&payload);
                Ok(())
            }
            ProtocolMessage::FilterAdd(payload) => {
                self.on_filter_add(&payload);
                Ok(())
            }
            ProtocolMessage::FilterClear => {
                self.on_filter_clear();
                Ok(())
            }
            ProtocolMessage::NotFound(payload) => {
                self.on_not_found(payload, self_ref);
                Ok(())
            }
            ProtocolMessage::Reject(data) => {
                self.on_reject(&data);
                Ok(())
            }
            ProtocolMessage::Alert(data) => {
                self.on_alert(&data);
                Ok(())
            }
            ProtocolMessage::GetAddr => {
                if !self.allow_peer_query() {
                    return Ok(());
                }
                const MAX_OUTBOUND_ADDR_PAYLOAD_BYTES: usize = 64 * 1024;
                let addresses = {
                    let mut rng = thread_rng();
                    let chosen = self
                        .local_node
                        .address_book()
                        .into_iter()
                        .filter(|addr| addr.endpoint().is_some_and(|e| e.port() > 0))
                        .choose_multiple(&mut rng, MAX_COUNT_TO_SEND);
                    // Clamp encoded payload within inbound Addr cap (64 KiB).
                    let mut kept = Vec::with_capacity(chosen.len());
                    let mut total_bytes = 9usize; // varint count upper bound
                    for addr in chosen {
                        let entry_size = neo_primitives::codec::Serializable::size(&addr);
                        if total_bytes.saturating_add(entry_size) > MAX_OUTBOUND_ADDR_PAYLOAD_BYTES
                        {
                            break;
                        }
                        total_bytes = total_bytes.saturating_add(entry_size);
                        kept.push(addr);
                    }
                    kept
                };
                if addresses.is_empty() {
                    return Ok(());
                }
                let payload = AddrPayload::create(addresses);
                // `getaddr` reply: address gossip is only batchable when this
                // node announces it on its own schedule, never as an answer.
                self.enqueue_immediate(NetworkMessage::new(ProtocolMessage::Addr(payload)))
                    .await
            }
            _ => Ok(()),
        }
    }
    pub(super) async fn send_verack(&mut self) -> ChannelResult<()> {
        let message = NetworkMessage::new(ProtocolMessage::Verack);
        self.send_wire_message(&message).await
    }
    pub(super) async fn send_wire_message(
        &mut self,
        message: &NetworkMessage,
    ) -> ChannelResult<()> {
        if let Err(err) = self.writer.send_message_immediate(message).await {
            if err.is_timeout() {
                crate::p2p::timeouts::inc_write_timeout();
            }
            tracing::warn!(
                target: "neo",
                endpoint = %self.endpoint,
                error = %err,
                "failed to send message to peer"
            );
            return Err(err.to_string());
        }

        self.last_sent = std::time::Instant::now();
        self.sent_commands.insert(message.command());
        Ok(())
    }
    pub(super) fn build_wire_message(
        message: &NetworkMessage,
    ) -> Option<crate::p2p::message::Message> {
        if let Some(raw) = message.wire_payload() {
            return crate::p2p::message::Message::from_wire_parts(
                message.flags,
                message.command(),
                raw,
            )
            .ok();
        }
        let payload = match message.payload.to_bytes() {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(
                    target: "neo",
                    error = %err,
                    "failed to serialize protocol payload for message handlers"
                );
                return None;
            }
        };
        Some(crate::p2p::message::Message::from_payload_with_flags(
            message.flags,
            message.command(),
            payload,
        ))
    }
}
