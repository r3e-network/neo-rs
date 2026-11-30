//! Actor-based remote node implementation for the Neo P2P protocol.
//! Submodules: handshake.rs, timers.rs, inventory.rs, outbound_queue.rs,
//! routing.rs, message_handlers.rs, pending_known_hashes.rs.

mod alerts;
mod bloom_filter;
mod handshake;
mod inventory;
mod lifecycle;
mod message_handlers;
mod outbound_queue;
mod peer_messages;
mod pending_known_hashes;
mod routing;
mod timers;

use super::{
    channels_config::ChannelsConfig,
    connection::{ConnectionState, PeerConnection},
    local_node::{LocalNode, RemoteNodeSnapshot},
    payloads::VersionPayload,
    peer::PeerCommand,
};
use crate::p2p::MessageCommand;
use crate::p2p::P2PContext;
use crate::p2p::error::P2PError as NetworkError;
use crate::p2p::events::NetworkMessageRef;
use crate::p2p::messages::{NetworkMessage, ProtocolMessage};
use crate::p2p::payloads::inv_payload::InvPayload;
use crate::p2p::peer_policy::{PeerContribution, PeerFault};
use crate::p2p::ports::RelayOutcome;
use crate::p2p::{InventoryType, VerifyResult};
use async_trait::async_trait;
use neo_actors::{Actor, ActorContext, ActorResult, Props, ScheduleHandle};
use neo_io_crate::{HashSetCache, IoResult};
use neo_primitives::UInt256;
use neo_primitives::time_provider::unix_secs;
use neo_protocol::protocol_settings::ProtocolSettings;
use std::net::SocketAddr;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, oneshot};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{debug, error, info, trace, warn};

use bloom_filter::BloomFilterState;
use lifecycle::HandshakeGateDecision;
pub use message_handlers::{
    MessageHandlerSubscription, register_message_received_handler,
    unregister_message_received_handler,
};
pub use outbound_queue::OutboundBatchStats;
use outbound_queue::{CommandBitSet, OutboundQueues};
use pending_known_hashes::PendingKnownHashes;

const READER_TASK_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Remote node actor responsible for protocol negotiation and message relay.
pub struct RemoteNode {
    system: Arc<dyn P2PContext>,
    connection: Arc<Mutex<PeerConnection>>,
    endpoint: SocketAddr,
    _local_endpoint: SocketAddr,
    local_version: VersionPayload,
    settings: Arc<ProtocolSettings>,
    config: ChannelsConfig,
    is_trusted: bool,
    inbound: bool,
    local_node: Arc<LocalNode>,
    remote_version: Option<VersionPayload>,
    handshake_complete: bool,
    handshake_done: Arc<AtomicBool>,
    reader_spawned: bool,
    reader_tasks: TaskTracker,
    reader_cancellation: CancellationToken,
    known_hashes: HashSetCache<UInt256>,
    sent_hashes: HashSetCache<UInt256>,
    pending_known_hashes: PendingKnownHashes,
    bloom_filter: BloomFilterState,
    timer: Option<ScheduleHandle>,
    handshake_timeout: Option<ScheduleHandle>,
    last_block_index: u32,
    _last_height_sent: u32,
    message_queues: OutboundQueues,
    sent_commands: CommandBitSet,
    verack_received: bool,
    ack_ready: bool,
    last_sent: Instant,
    /// One-shot timer that closes the pending batch delay window.
    batch_timer: Option<ScheduleHandle>,
    /// Identifies the currently armed batch timer so a stale `FlushBatch`
    /// message can never cancel or replace a newer batch deadline.
    batch_generation: u64,
    /// Bounded outbound batching telemetry for this peer.
    batch_stats: OutboundBatchStats,
    /// Indicates if the remote peer advertised FullNode capability.
    is_full_node: bool,
    /// When this actor took over the connection; used in failure reports.
    connected_at: Instant,
    /// Messages read from the peer and handed to this actor.
    messages_received: u64,
    /// Command of the most recent message read from the peer.
    last_received_command: Option<MessageCommand>,
}

impl RemoteNode {
    fn should_skip_inventory(&self, hash: &UInt256) -> bool {
        self.pending_known_hashes.contains(hash)
            || self.known_hashes.contains(hash)
            || self.sent_hashes.contains(hash)
    }

    fn try_relay_inventory_hash(inventory: &mut super::RelayInventory) -> IoResult<UInt256> {
        match inventory {
            super::RelayInventory::Block(block) => block.try_hash(),
            super::RelayInventory::Transaction(tx) => tx.try_hash(),
            super::RelayInventory::Extensible(ext) => ext.try_hash(),
        }
    }

    fn dispatch_message_received(&self, message: &NetworkMessage) -> bool {
        message_handlers::with_handlers(|handlers| {
            if handlers.is_empty() {
                return true;
            }
            // Serialize/decompress only when a handler actually needs the
            // wire-format message. Building it unconditionally doubled LZ4
            // work and transient allocations for every inbound frame.
            let Some(wire_message) = RemoteNode::build_wire_message(message) else {
                return true;
            };
            let message_ref = NetworkMessageRef {
                command: wire_message.command,
                payload_raw: wire_message.payload_raw,
            };
            for entry in handlers {
                if !entry
                    .handler
                    .remote_node_message_received_handler(&self.system, &message_ref)
                {
                    return false;
                }
            }
            true
        })
    }

    /// Builds the remote-node state for one established connection.
    pub fn new(
        system: Arc<dyn P2PContext>,
        local_node: Arc<LocalNode>,
        connection: Arc<Mutex<PeerConnection>>,
        endpoint: SocketAddr,
        local_endpoint: SocketAddr,
        local_version: VersionPayload,
        settings: Arc<ProtocolSettings>,
        config: ChannelsConfig,
        is_trusted: bool,
        inbound: bool,
    ) -> Self {
        let cache_capacity = config.max_known_hashes.max(1);
        Self {
            system,
            local_node,
            connection,
            endpoint,
            _local_endpoint: local_endpoint,
            local_version,
            settings,
            config,
            is_trusted,
            inbound,
            remote_version: None,
            handshake_complete: false,
            handshake_done: Arc::new(AtomicBool::new(false)),
            reader_spawned: false,
            reader_tasks: TaskTracker::new(),
            reader_cancellation: CancellationToken::new(),
            known_hashes: HashSetCache::new(cache_capacity),
            sent_hashes: HashSetCache::new(cache_capacity),
            pending_known_hashes: PendingKnownHashes::new(cache_capacity),
            bloom_filter: BloomFilterState::default(),
            timer: None,
            handshake_timeout: None,
            last_block_index: 0,
            _last_height_sent: 0,
            message_queues: OutboundQueues::default(),
            sent_commands: CommandBitSet::default(),
            verack_received: false,
            ack_ready: true,
            last_sent: Instant::now(),
            batch_timer: None,
            batch_generation: 0,
            batch_stats: OutboundBatchStats::default(),
            is_full_node: false,
            connected_at: Instant::now(),
            messages_received: 0,
            last_received_command: None,
        }
    }

    /// Builds actor `Props` spawning a `RemoteNode` for this connection.
    pub fn props(
        system: Arc<dyn P2PContext>,
        local_node: Arc<LocalNode>,
        connection: Arc<Mutex<PeerConnection>>,
        endpoint: SocketAddr,
        local_endpoint: SocketAddr,
        local_version: VersionPayload,
        settings: Arc<ProtocolSettings>,
        config: ChannelsConfig,
        is_trusted: bool,
        inbound: bool,
    ) -> Props {
        Props::new(move || {
            Self::new(
                Arc::clone(&system),
                Arc::clone(&local_node),
                Arc::clone(&connection),
                endpoint,
                local_endpoint,
                local_version.clone(),
                Arc::clone(&settings),
                config.clone(),
                is_trusted,
                inbound,
            )
        })
    }

    async fn on_inbound(&mut self, message: NetworkMessage, ctx: &mut ActorContext) -> ActorResult {
        let command = message.command();
        self.messages_received += 1;
        self.last_received_command = Some(command);
        debug!(target: "neo", endpoint = %self.endpoint, ?command, "processing inbound message");
        if !self.dispatch_message_received(&message) {
            trace!(
                target: "neo",
                ?command,
                "message processing cancelled by handler"
            );
            return Ok(());
        }

        match Self::handshake_gate_decision(
            self.remote_version.is_some(),
            self.handshake_complete,
            command,
        ) {
            HandshakeGateDecision::AcceptVersion => {
                if let ProtocolMessage::Version(payload) = message.payload {
                    self.on_version(payload, ctx).await
                } else {
                    let error = NetworkError::ProtocolViolation {
                        peer: self.endpoint,
                        violation: "expected version payload".to_string(),
                    };
                    self.fail(ctx, error).await
                }
            }
            HandshakeGateDecision::AcceptVerack => self.on_verack(ctx).await,
            HandshakeGateDecision::AcceptProtocol => self.forward_protocol(message, ctx).await,
            HandshakeGateDecision::Reject(reason) => {
                let error = NetworkError::ProtocolViolation {
                    peer: self.endpoint,
                    violation: reason.to_string(),
                };
                self.fail(ctx, error).await
            }
        }
    }

    async fn on_version(&mut self, payload: VersionPayload, ctx: &mut ActorContext) -> ActorResult {
        if payload.network != self.settings.network {
            // A node on another network (mainnet dialing a testnet port) is
            // misconfigured rather than hostile: drop it without scoring.
            let error = NetworkError::ConnectionError(format!(
                "network magic mismatch (expected {:#X}, received {:#X})",
                self.settings.network, payload.network
            ));
            return self.fail(ctx, error).await;
        }

        {
            let mut connection = self.connection.lock().await;

            // Check compression based on capabilities (C# parity)
            let local_allows = !self.local_version.capabilities.iter().any(|c| {
                matches!(
                    c,
                    crate::p2p::capabilities::NodeCapability::DisableCompression
                )
            });
            let remote_allows = !payload.capabilities.iter().any(|c| {
                matches!(
                    c,
                    crate::p2p::capabilities::NodeCapability::DisableCompression
                )
            });

            connection.compression_allowed =
                self.config.enable_compression && local_allows && remote_allows;
            connection.set_node_info();
        }

        let snapshot = self.build_snapshot(&payload);

        let Some(parent) = ctx.parent() else {
            return Ok(());
        };

        debug!(
            target: "neo",
            endpoint = %self.endpoint,
            user_agent = %payload.user_agent,
            start_height = snapshot.last_block_index,
            listen_port = snapshot.listen_tcp_port,
            allow_compression = !payload.capabilities
                .iter()
                .any(|c| matches!(c, crate::p2p::capabilities::NodeCapability::DisableCompression)),
            "received version payload"
        );

        let self_ref = ctx.self_ref();
        let (reply_tx, reply_rx) = oneshot::channel();
        if let Err(err) = parent.tell(PeerCommand::ConnectionEstablished {
            actor: self_ref,
            snapshot: snapshot.clone(),
            is_trusted: self.is_trusted,
            inbound: self.inbound,
            version: payload.clone(),
            reply: reply_tx,
        }) {
            warn!(
                target: "neo",
                error = %err,
                "failed to notify parent about established connection"
            );
            let error = NetworkError::ConnectionError(
                "unable to coordinate connection establishment with local node".to_string(),
            );
            return self.fail(ctx, error).await;
        }

        match reply_rx.await {
            Ok(true) => {
                self.remote_version = Some(payload.clone());
                self.last_block_index = snapshot.last_block_index;
                // Set is_full_node based on FullNode capability presence
                self.is_full_node = payload
                    .capabilities
                    .iter()
                    .any(|cap| matches!(cap, super::payloads::NodeCapability::FullNode { .. }));
                self.local_node
                    .update_peer_height(&self.endpoint, snapshot.last_block_index);
                debug!(
                    target: "neo",
                    endpoint = %self.endpoint,
                    is_full_node = self.is_full_node,
                    "connection accepted by local node"
                );
            }
            Ok(false) => {
                debug!(
                    target: "neo",
                    endpoint = %self.endpoint,
                    "connection rejected by local node"
                );
                // Refused by our own limits or policy: not the peer's fault.
                let error = NetworkError::ConnectionError(
                    "connection rejected by local node policy".to_string(),
                );
                return self.fail(ctx, error).await;
            }
            Err(_) => {
                debug!(
                    target: "neo",
                    endpoint = %self.endpoint,
                    "connection authorization response dropped"
                );
                let error = NetworkError::ConnectionError(
                    "connection authorization response dropped".to_string(),
                );
                return self.fail(ctx, error).await;
            }
        }

        debug!(target: "neo", endpoint = %self.endpoint, "sending verack after version");
        self.send_verack().await?;
        debug!(target: "neo", endpoint = %self.endpoint, "verack sent after version");
        Ok(())
    }

    async fn on_verack(&mut self, ctx: &mut ActorContext) -> ActorResult {
        self.cancel_handshake_timeout();
        {
            let mut connection = self.connection.lock().await;
            connection.set_state(ConnectionState::Ready);
        }
        self.handshake_complete = true;
        self.handshake_done.store(true, Ordering::Relaxed);
        self.verack_received = true;
        self.ack_ready = true;
        self.local_node
            .update_peer_height(&self.endpoint, self.last_block_index);

        info!(
            target: "neo",
            endpoint = %self.endpoint,
            last_block_index = self.last_block_index,
            "verack received; handshake complete"
        );

        if let Some(version) = self.remote_version.clone()
            && let Err(err) = self
                .system
                .task_manager()
                .register_peer(ctx.self_ref(), version)
        {
            warn!(target: "neo", error = %err, "failed to notify task manager about session registration");
        }

        self.flush_queue().await
    }

    async fn fail(&mut self, ctx: &mut ActorContext, error: NetworkError) -> ActorResult {
        // What the peer did before closing says whether a failure is a refused
        // handshake, a peer that dropped a working session, or a stall.
        warn!(
            target: "neo",
            endpoint = %self.endpoint,
            inbound = self.inbound,
            handshake_complete = self.handshake_complete,
            connected_for_ms = self.connected_at.elapsed().as_millis() as u64,
            sent = self.batch_stats.messages_written,
            received = self.messages_received,
            last_received = ?self.last_received_command,
            error = %error,
            "remote node failure"
        );
        // Only errors that evidence a fault the peer committed are scored;
        // timeouts, resets and local refusals just end the session.
        if let Some(fault) = error.peer_fault() {
            self.record_fault(fault).await;
        }
        if !self.inbound
            && let Some(parent) = ctx.parent()
            && let Err(err) = parent.tell(PeerCommand::ConnectionFailed {
                endpoint: self.endpoint,
            })
        {
            error!(target: "neo", error = %err, "failed to notify parent about connection failure");
        }
        ctx.stop_self()?;
        Ok(())
    }

    /// Scores a fault committed by this peer; bans the address when its
    /// reputation has fallen below the threshold.
    async fn record_fault(&self, fault: PeerFault) {
        self.local_node
            .penalize(self.endpoint.ip(), fault, self.is_trusted)
            .await;
    }

    /// Acts on the verification verdict of an inventory this node relayed.
    ///
    /// The system layer tells the verdict back to the actor that submitted the
    /// inventory, so it arrives here with the peer already known. A block that
    /// fails verification gets the peer scored and disconnected; the peer that
    /// delivered a block that passed is credited.
    async fn on_relay_outcome(
        &mut self,
        outcome: &RelayOutcome,
        ctx: &mut ActorContext,
    ) -> ActorResult {
        if let Some(contribution) = relay_contribution(outcome.inventory_type, outcome.result) {
            self.local_node
                .reward(self.endpoint.ip(), contribution)
                .await;
            return Ok(());
        }

        let Some(fault) = relay_fault(outcome.inventory_type, outcome.result) else {
            return Ok(());
        };

        warn!(
            target: "neo",
            endpoint = %self.endpoint,
            inbound = self.inbound,
            inventory_type = ?outcome.inventory_type,
            hash = %outcome.hash,
            block_index = ?outcome.block_index,
            result = %outcome.result,
            "peer relayed inventory that failed verification; disconnecting"
        );
        self.record_fault(fault).await;
        ctx.stop_self()?;
        Ok(())
    }

    fn build_snapshot(&self, version: &VersionPayload) -> RemoteNodeSnapshot {
        let listen_tcp_port = version
            .capabilities
            .iter()
            .find_map(|capability| match capability {
                super::payloads::NodeCapability::TcpServer { port } => Some(*port),
                _ => None,
            })
            .unwrap_or(self.endpoint.port());

        let last_block_index = version
            .capabilities
            .iter()
            .find_map(|capability| match capability {
                super::payloads::NodeCapability::FullNode { start_height } => Some(*start_height),
                _ => None,
            })
            .unwrap_or(0);

        let services = service_mask(&version.capabilities);

        RemoteNodeSnapshot {
            remote_address: self.endpoint,
            remote_port: self.endpoint.port(),
            listen_tcp_port,
            last_block_index,
            version: version.version,
            services,
            timestamp: unix_secs(),
        }
    }
}

/// The service bits a peer advertises. A capability type this node does not
/// know keeps the byte it was sent with, and the mask is only 64 bits wide.
fn service_mask(capabilities: &[super::payloads::NodeCapability]) -> u64 {
    capabilities.iter().fold(0u64, |mask, capability| {
        let bit = u32::from(capability.capability_type().to_byte());
        match 1u64.checked_shl(bit) {
            Some(flag) => mask | flag,
            None => mask,
        }
    })
}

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
                RemoteNodeCommand::RelayInventory(mut inventory) => {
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
                    if self.should_skip_inventory(&hash) {
                        return Ok(());
                    }
                    let inv = InvPayload::create(inventory_type, &[hash]);
                    self.enqueue_message(NetworkMessage::new(ProtocolMessage::Inv(inv)))
                        .await
                }
                RemoteNodeCommand::SendInventory { inventory } => {
                    // Send the full inventory payload directly (no INV/GETDATA dance).
                    let message = match inventory {
                        super::RelayInventory::Block(block) => {
                            NetworkMessage::new(ProtocolMessage::Block(block))
                        }
                        super::RelayInventory::Transaction(tx) => {
                            NetworkMessage::new(ProtocolMessage::Transaction(tx))
                        }
                        super::RelayInventory::Extensible(payload) => {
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
        // Drain the pending batch while the stream is still open so coalesced
        // inventory/relay traffic is not silently discarded at teardown.
        self.drain_pending_batch().await;
        self.stop_reader().await;
        {
            let mut connection = self.connection.lock().await;
            if let Err(err) = connection.close().await {
                warn!(target: "neo", error = %err, "error shutting down TCP stream during stop");
            }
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
    /// Relays an inventory to the peer per relay policy.
    RelayInventory(super::RelayInventory),
    /// Sends an inventory to the peer unconditionally.
    SendInventory {
        /// The inventory to send.
        inventory: super::RelayInventory,
    },
}

/// Maps a verification verdict to the fault its sender committed, if any.
///
/// Only verdicts that judge the content count. Results caused by timing
/// (`Expired`, `NotYetValid`), duplicates, or local conditions (`OutOfMemory`,
/// `UnableToVerify`, `LocalFailure`) are not the sender's fault. Only blocks are
/// scored: transaction verdicts come from the preverification router, which
/// carries no reply address, so they never reach the peer's actor.
fn relay_fault(inventory_type: InventoryType, result: VerifyResult) -> Option<PeerFault> {
    let content_rejected = matches!(
        result,
        VerifyResult::Invalid
            | VerifyResult::InvalidScript
            | VerifyResult::InvalidAttribute
            | VerifyResult::InvalidSignature
            | VerifyResult::OverSize
            | VerifyResult::PolicyFail
    );
    (content_rejected && inventory_type == InventoryType::Block).then_some(PeerFault::InvalidBlock)
}

/// Maps a verification verdict to the contribution its sender made, if any.
///
/// Only the first peer to deliver a block sees `Succeed`; the others are
/// answered `AlreadyExists`, so a block is credited once. Verdicts for
/// transactions and extensible payloads are not credited: they do not reach
/// this actor with the sender known.
fn relay_contribution(
    inventory_type: InventoryType,
    result: VerifyResult,
) -> Option<PeerContribution> {
    (inventory_type == InventoryType::Block && result == VerifyResult::Succeed)
        .then_some(PeerContribution::ValidBlock)
}

#[cfg(test)]
mod tests {
    use super::{
        RemoteNode, lifecycle::HandshakeGateDecision, message_handlers,
        register_message_received_handler, service_mask,
    };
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
        let mut block = Block::new();
        let expected = block.try_hash().expect("hash");
        let mut inventory = RelayInventory::Block(block);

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
        fn remote_node_message_received_handler(
            &self,
            _system: &dyn std::any::Any,
            _message: &NetworkMessageRef,
        ) -> bool {
            self.invocations.fetch_add(1, Ordering::Relaxed);
            true
        }
    }

    #[test]
    fn register_handler_tracks_subscription() {
        message_handlers::reset();

        let handler = Arc::new(TestHandler::default());
        let subscription = register_message_received_handler(handler.clone());
        let count = message_handlers::with_handlers(<[_]>::len);
        assert_eq!(count, 1);

        drop(subscription);
        let count = message_handlers::with_handlers(<[_]>::len);
        assert_eq!(count, 0);
    }

    #[test]
    fn handler_iteration_allows_unregister_during_callback() {
        message_handlers::reset();

        let handler = Arc::new(TestHandler::default());
        let mut subscription = Some(register_message_received_handler(handler));

        let seen = message_handlers::with_handlers(|handlers| {
            let seen = handlers.len();
            subscription.take().expect("subscription").unregister();
            seen
        });

        assert_eq!(seen, 1);
        let count = message_handlers::with_handlers(<[_]>::len);
        assert_eq!(count, 0);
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
        assert_eq!(
            relay_fault(InventoryType::Extensible, VerifyResult::Invalid),
            None
        );
    }
}
