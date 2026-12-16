//! Actor message handling and `RemoteNodeCommand` definitions.

use super::RemoteNode;
use crate::p2p::InventoryType;
use crate::p2p::error::P2PError as NetworkError;
use crate::p2p::messages::{NetworkMessage, ProtocolMessage};
use crate::p2p::peer::PeerCommand;
use crate::p2p::peer_policy::PeerFault;
use crate::p2p::ports::RelayOutcome;
use async_trait::async_trait;
use neo_actors::{Actor, ActorContext, ActorResult};
use neo_primitives::{UInt160, UInt256};
use std::sync::Arc;
use tracing::{debug, trace, warn};

#[async_trait]
impl Actor for RemoteNode {
    async fn handle(
        &mut self,
        message: Box<dyn std::any::Any + Send>,
        ctx: &mut ActorContext,
    ) -> ActorResult {
        if let Some(outcome) = message.downcast_ref::<RelayOutcome>() {
            return self.on_relay_outcome(outcome, ctx).await;
        }

        let outcome = match message.downcast::<RemoteNodeCommand>() {
            Ok(command) => match *command {
                RemoteNodeCommand::StartProtocol => self.start_protocol(ctx).await,
                RemoteNodeCommand::Send(message) => self.enqueue_message(message).await,
                RemoteNodeCommand::Inbound(message) => self.on_inbound(message, ctx).await,
                RemoteNodeCommand::ConnectionError { error } => self.fail(ctx, error).await,
                RemoteNodeCommand::HandshakeTimeout => {
                    if self.handshake_complete {
                        return Ok(());
                    }
                    // A silent peer is more often slow or behind a bad link
                    // than hostile; the session ends without a penalty.
                    let error = NetworkError::timeout("handshake");
                    self.fail(ctx, error).await
                }
                RemoteNodeCommand::TimerTick => self.on_timer(ctx).await,
                RemoteNodeCommand::FlushBatch { generation } => {
                    if generation == self.batch_generation {
                        // The armed deadline elapsed: release the timer slot so
                        // the next sparse batch can arm its own.
                        self.batch_timer = None;
                        self.flush_queue().await
                    } else {
                        // A newer batch already owns the timer slot.
                        Ok(())
                    }
                }
                RemoteNodeCommand::Disconnect { reason, fault } => {
                    debug!(target: "neo", endpoint = %self.endpoint, reason, "disconnecting remote node");
                    if let Some(fault) = fault {
                        self.record_fault(fault).await;
                    }
                    ctx.stop_self()?;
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
                            NetworkMessage::new(ProtocolMessage::Block(block))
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
            },
            Err(other) => {
                // Drop unknown message types quietly to avoid log spam and mismatched routing.
                trace!(
                    target: "neo",
                    message_type_id = ?other.as_ref().type_id(),
                    "unknown message routed to remote node actor"
                );
                Ok(())
            }
        };

        // Keep the batch deadline in sync with the queue after every command:
        // arms the one-shot timer for a new sparse batch and cancels it once the
        // batch is written or the acknowledgement gate closes.
        self.sync_batch_timer(ctx);
        outcome
    }

    async fn post_stop(&mut self, ctx: &mut ActorContext) -> ActorResult {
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
        if let Some(parent) = ctx.parent() {
            let self_ref = ctx.self_ref();
            if let Err(err) = parent.tell(PeerCommand::ConnectionTerminated { actor: self_ref }) {
                trace!(target: "neo", error = %err, "failed to notify parent about remote node termination");
            }
        }
        Ok(())
    }
}

/// Remote node control messages.
#[derive(Debug, Clone)]
pub enum RemoteNodeCommand {
    /// Begins the version/verack handshake.
    StartProtocol,
    /// Serializes and sends a protocol message to the peer.
    Send(NetworkMessage),
    /// Delivers a message received from the peer.
    Inbound(NetworkMessage),
    /// The underlying connection hit a network error.
    ConnectionError {
        /// The error that ended the connection.
        error: NetworkError,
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
    /// The handshake deadline elapsed without completion.
    HandshakeTimeout,
    /// Periodic timer tick driving timeouts and queue drains.
    TimerTick,
    /// The bounded batch delay window elapsed.
    FlushBatch {
        /// Identifies the timer slot that fired.
        generation: u64,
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
