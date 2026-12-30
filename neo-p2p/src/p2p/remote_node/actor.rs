//! Command handling and `RemoteNodeCommand` definitions.

use super::RemoteNode;
use crate::p2p::messages::{NetworkMessage, ProtocolMessage};
use crate::p2p::peer_policy::PeerFault;
use crate::p2p::{ChannelResult, InventoryType, LocalNodeHandle, PeerRef};
use neo_primitives::{UInt160, UInt256};
use std::sync::Arc;
use tracing::{debug, warn};

impl RemoteNode {
    pub(super) async fn handle_command(
        &mut self,
        command: RemoteNodeCommand,
        self_ref: &PeerRef,
        parent: &LocalNodeHandle,
    ) -> ChannelResult<()> {
        match command {
            RemoteNodeCommand::StartProtocol => self.start_protocol(self_ref, parent).await,
            RemoteNodeCommand::Send(message) => self.enqueue_message(message).await,
            RemoteNodeCommand::SendFullNode(message) => {
                if !self.is_full_node {
                    return Ok(());
                }
                self.enqueue_message(message).await
            }
            RemoteNodeCommand::Inbound(message, weight) => {
                self.on_inbound(message, weight, self_ref, parent).await
            }
            RemoteNodeCommand::ConnectionError { error } => self.fail(parent, error).await,
            RemoteNodeCommand::ExpectRepeat { hash } => {
                self.expected_repeats.try_add(hash);
                Ok(())
            }
            RemoteNodeCommand::ForgetTimedOutTransactionHash { hash } => {
                // The manager and this session process their queues independently.
                // Recheck before dropping a receipt. Keep pending requests intact.
                if (self.known_hashes.contains(&hash) || self.sent_hashes.contains(&hash))
                    && !self.system.contains_transaction(&hash).exists()
                {
                    self.known_hashes.remove(&hash);
                    self.sent_hashes.remove(&hash);
                }
                Ok(())
            }
            RemoteNodeCommand::Disconnect { reason, fault } => {
                debug!(target: "neo", endpoint = %self.endpoint, reason, "disconnecting remote node");
                if let Some(fault) = fault {
                    self.record_fault(fault).await;
                }
                self.stop_requested = true;
                Ok(())
            }
            RemoteNodeCommand::RelayHash {
                inventory_type,
                hash,
                tx_accounts,
            } => {
                if !self.is_full_node {
                    return Ok(());
                }
                if inventory_type == InventoryType::Transaction
                    && !self.matches_tx_bloom_filter(&hash, tx_accounts.as_deref())
                {
                    return Ok(());
                }
                self.relay_inv_hash(inventory_type, hash).await
            }
            RemoteNodeCommand::RelayInventory(mut inventory) => {
                if !self.is_full_node {
                    return Ok(());
                }
                // Relay by sending an INV announcement containing the hash.
                // The peer will respond with GETDATA if it needs the full payload.
                let inventory_type = inventory.inventory_type();
                let hash = match Self::try_relay_inventory_hash(&mut inventory) {
                    Ok(hash) => hash,
                    Err(error) => {
                        warn!(
                            target: "neo",
                            endpoint = %self.endpoint,
                            inventory_type = ?inventory_type,
                            error = %error,
                            "inventory hash computation failed, dropping relay"
                        );
                        return Ok(());
                    }
                };
                if let super::super::RelayInventory::Transaction(ref tx) = inventory
                    && !self.bloom_filter.matches_transaction_with_hash(&hash, tx)
                {
                    return Ok(());
                }
                self.relay_inv_hash(inventory_type, hash).await
            }
            RemoteNodeCommand::SendFilteredTx(mut message) => {
                if !self.is_full_node {
                    return Ok(());
                }
                if let ProtocolMessage::Transaction(ref mut tx) = message.payload
                    && !self.matches_tx_inventory_bloom(tx)
                {
                    return Ok(());
                }
                self.enqueue_message(message).await
            }
            RemoteNodeCommand::SendInventory { mut inventory } => {
                if !self.is_full_node {
                    return Ok(());
                }
                if let super::super::RelayInventory::Transaction(ref mut tx) = inventory
                    && !self.matches_tx_inventory_bloom(tx)
                {
                    return Ok(());
                }
                // Send the full inventory payload directly (no INV/GETDATA dance).
                let message = match inventory {
                    super::super::RelayInventory::Block(block) => {
                        NetworkMessage::new(ProtocolMessage::Block(block.as_ref().clone()))
                    }
                    super::super::RelayInventory::Transaction(tx) => {
                        NetworkMessage::new(ProtocolMessage::Transaction(tx))
                    }
                    super::super::RelayInventory::Extensible(payload) => {
                        NetworkMessage::new(ProtocolMessage::Extensible(payload))
                    }
                };
                self.enqueue_message(message).await
            }
        }
    }

    pub(super) async fn teardown(&mut self) {
        const TEARDOWN_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

        // Drain the pending batch with a bounded deadline so a blackholed/zero-window
        // peer cannot pin its connection slot for 35-65s or stall node shutdown.
        let _ = tokio::time::timeout(TEARDOWN_IO_TIMEOUT, self.drain_pending_batch()).await;
        self.stop_reader().await;
        match tokio::time::timeout(TEARDOWN_IO_TIMEOUT, self.writer.close()).await {
            Ok(Err(err)) => {
                warn!(target: "neo", error = %err, "error shutting down TCP stream during stop");
            }
            Err(_) => {
                warn!(target: "neo", endpoint = %self.endpoint, "timed out shutting down TCP stream during stop");
            }
            Ok(Ok(())) => {}
        }
        self.known_hashes.clear();
        self.sent_hashes.clear();
        self.pending_known_hashes.clear();
        self.bloom_filter.clear();
        self.cancel_timer();
        self.cancel_handshake_timeout();
    }
}

/// Remote node control messages.
#[derive(Debug, Clone)]
pub enum RemoteNodeCommand {
    /// Begins the version/verack handshake.
    StartProtocol,
    /// Serializes and sends a protocol message to the peer.
    Send(NetworkMessage),
    /// Serializes and sends a pre-built fanout message only to full-node peers.
    SendFullNode(NetworkMessage),
    /// Evaluates the peer's bloom filter and sends a shared transaction wire message.
    SendFilteredTx(NetworkMessage),
    /// Delivers a message received from the peer along with its reserved inbound weight.
    Inbound(NetworkMessage, usize),
    /// Allows one repeated delivery of an evicted/released block hash.
    ExpectRepeat {
        /// Block hash expected to be delivered again.
        hash: UInt256,
    },
    /// Release cached inventory after a local witness eviction, without sending a message.
    ForgetTimedOutTransactionHash {
        /// The transaction ID to reconsider on the next announcement.
        hash: UInt256,
    },
    /// The underlying connection hit a network error.
    ConnectionError {
        /// The error that ended the connection.
        error: crate::p2p::error::P2PError,
    },
    /// Tears the connection down with the given reason.
    ///
    /// `fault` scores the peer when the disconnect is a consequence of
    /// something it did; `None` for local, protocol-neutral reasons.
    Disconnect {
        /// Human-readable disconnect reason.
        reason: String,
        /// The fault that caused the disconnect, if any.
        fault: Option<PeerFault>,
    },
    /// Relays a precomputed inventory `(inventory_type, hash)` to the peer.
    RelayHash {
        /// Inventory category.
        inventory_type: InventoryType,
        /// Precomputed inventory hash.
        hash: UInt256,
        /// Transaction signer accounts used for bloom-filter evaluation without cloning the tx.
        tx_accounts: Option<Arc<[UInt160]>>,
    },
    /// Relays an inventory to the peer per relay policy.
    RelayInventory(super::super::RelayInventory),
    /// Sends an inventory to the peer unconditionally.
    SendInventory {
        /// The inventory to send.
        inventory: super::super::RelayInventory,
    },
}
