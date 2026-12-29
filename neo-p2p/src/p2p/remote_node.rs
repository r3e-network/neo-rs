//! Actor-based remote node implementation for the Neo P2P protocol.
//! Submodules: handshake.rs, timers.rs, inventory.rs, outbound_queue.rs,
//! routing.rs, message_handlers.rs, pending_known_hashes.rs.

mod actor;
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
#[cfg(test)]
mod tests;
mod timers;

pub use actor::RemoteNodeCommand;

use super::{
    channels_config::ChannelsConfig,
    connection::{ConnectionState, PeerConnection, PeerReader, PeerWriter},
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
use crate::p2p::{
    ChannelResult, InventoryType, LocalNodeHandle, PeerRef, TaskManagerHandle, VerifyResult,
};
use neo_primitives::UInt256;
use neo_primitives::codec::{HashSetCache, IoResult};
use neo_primitives::time_provider::unix_secs;
use neo_protocol::protocol_settings::ProtocolSettings;
use std::net::SocketAddr;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{debug, error, info, trace, warn};

use bloom_filter::BloomFilterState;
use lifecycle::HandshakeGateDecision;
pub(crate) use message_handlers::{MessageHandlerEntry, MessageHandlerRegistry};
pub use message_handlers::{MessageHandlerSubscription, unregister_message_received_handler};
pub use outbound_queue::OutboundBatchStats;
use outbound_queue::{CommandBitSet, OutboundQueues};
use pending_known_hashes::PendingKnownHashes;

const READER_TASK_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_INBOUND_QUEUED_BYTES: usize = 8 * 1024 * 1024;
const MAX_GLOBAL_INBOUND_QUEUED_BYTES: usize = 256 * 1024 * 1024;
const PEER_QUERY_BURST: f64 = 256.0;
const PEER_QUERY_REFILL_PER_SEC: f64 = 64.0;

/// Tracks per-peer and per-`LocalNode` queued inbound bytes and returns any
/// unread remainder to the global counter when the last handle drops.
pub(super) struct InboundQueueAccount {
    peer_bytes: AtomicUsize,
    peer_notify: Notify,
    global_bytes: Arc<AtomicUsize>,
    global_notify: Arc<Notify>,
}

impl InboundQueueAccount {
    fn new(global_bytes: Arc<AtomicUsize>, global_notify: Arc<Notify>) -> Self {
        Self {
            peer_bytes: AtomicUsize::new(0),
            peer_notify: Notify::new(),
            global_bytes,
            global_notify,
        }
    }

    pub(super) fn try_reserve(&self, weight: usize) -> bool {
        let peer_cur = self.peer_bytes.load(Ordering::Acquire);
        if peer_cur != 0 && peer_cur.saturating_add(weight) > MAX_INBOUND_QUEUED_BYTES {
            return false;
        }
        loop {
            let global_cur = self.global_bytes.load(Ordering::Acquire);
            if global_cur != 0
                && global_cur.saturating_add(weight) > MAX_GLOBAL_INBOUND_QUEUED_BYTES
            {
                return false;
            }
            let global_next = global_cur.saturating_add(weight);
            if self
                .global_bytes
                .compare_exchange_weak(global_cur, global_next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.peer_bytes.fetch_add(weight, Ordering::AcqRel);
                return true;
            }
        }
    }

    pub(super) fn release(&self, weight: usize) {
        let mut released = 0usize;
        let _ = self
            .peer_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                released = cur.min(weight);
                Some(cur - released)
            });
        if released > 0 {
            let _ = self
                .global_bytes
                .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    Some(cur.saturating_sub(released))
                });
            self.peer_notify.notify_one();
            self.global_notify.notify_waiters();
        }
    }

    pub(super) fn peer_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.peer_notify.notified()
    }

    pub(super) fn global_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.global_notify.notified()
    }
}

impl Drop for InboundQueueAccount {
    fn drop(&mut self) {
        let remaining = self.peer_bytes.swap(0, Ordering::AcqRel);
        if remaining > 0 {
            let _ = self
                .global_bytes
                .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    Some(cur.saturating_sub(remaining))
                });
            self.global_notify.notify_waiters();
        }
    }
}

pub(super) fn inbound_message_weight(message: &NetworkMessage) -> usize {
    let wire_len = message.wire_payload_len();
    message.payload.wire_payload_size().max(wire_len).max(256)
}

/// Remote node actor responsible for protocol negotiation and message relay.
pub struct RemoteNode {
    system: Arc<dyn P2PContext>,
    reader: Option<PeerReader>,
    writer: PeerWriter,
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
    handshake_notify: Arc<Notify>,
    reader_spawned: bool,
    reader_tasks: TaskTracker,
    reader_cancellation: CancellationToken,
    known_hashes: HashSetCache<UInt256>,
    expected_repeats: HashSetCache<UInt256>,
    sent_hashes: HashSetCache<UInt256>,
    pending_known_hashes: PendingKnownHashes,
    bloom_filter: BloomFilterState,
    timer_armed: bool,
    handshake_deadline: Option<tokio::time::Instant>,
    stop_requested: bool,
    last_block_index: u32,
    _last_height_sent: u32,
    message_queues: OutboundQueues,
    sent_commands: CommandBitSet,
    verack_received: bool,
    ack_ready: bool,
    last_sent: Instant,
    /// Bounded outbound batching telemetry for this peer.
    batch_stats: OutboundBatchStats,
    /// Indicates if the remote peer advertised FullNode capability.
    is_full_node: bool,
    /// When this actor took over the connection; used in failure reports.
    connected_at: Instant,
    /// Messages read from the peer and handed to this actor.
    messages_received: u64,
    /// When the most recent complete frame was received from the peer.
    last_received: Instant,
    /// Command of the most recent message read from the peer.
    last_received_command: Option<MessageCommand>,
    /// Approximate decompressed bytes of inbound messages waiting in this actor's mailbox,
    /// accounted against both the per-peer and per-`LocalNode` caps.
    inbound_queue: Arc<InboundQueueAccount>,
    /// Per-peer query rate-limiter tokens for expensive read/sync requests.
    query_tokens: f64,
    /// Last refill timestamp for [`Self::query_tokens`].
    query_last_refill: Instant,
    /// Last time this peer was served a `Mempool` inventory dump.
    last_mempool_reply: Option<Instant>,
    /// Highest contiguous height re-forwarded from a known-hash frontier retry burst.
    pub(super) reprocess_frontier: u32,
    /// Block index ranges requested from this peer (`(start, count)`), bounded.
    requested_block_ranges: std::collections::VecDeque<(u32, u32)>,
    /// Block hashes explicitly requested from this peer via `GetData(Block)`.
    requested_block_hashes: HashSetCache<UInt256>,
}

impl std::fmt::Debug for RemoteNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteNode")
            .field("endpoint", &self.endpoint)
            .field("inbound", &self.inbound)
            .field("is_trusted", &self.is_trusted)
            .field("handshake_complete", &self.handshake_complete)
            .field("last_block_index", &self.last_block_index)
            .field("messages_received", &self.messages_received)
            .finish_non_exhaustive()
    }
}

impl RemoteNode {
    pub(super) fn allow_peer_query(&mut self) -> bool {
        self.allow_peer_query_weighted(1.0)
    }

    pub(super) fn allow_peer_query_weighted(&mut self, cost: f64) -> bool {
        let now = Instant::now();
        let elapsed = now
            .saturating_duration_since(self.query_last_refill)
            .as_secs_f64();
        self.query_tokens =
            (self.query_tokens + elapsed * PEER_QUERY_REFILL_PER_SEC).min(PEER_QUERY_BURST);
        self.query_last_refill = now;
        if self.query_tokens >= cost {
            self.query_tokens -= cost;
            true
        } else {
            false
        }
    }

    fn requested_or_received(&self, hash: &UInt256) -> bool {
        self.pending_known_hashes.contains(hash) || self.known_hashes.contains(hash)
    }

    fn should_skip_inventory(&self, hash: &UInt256) -> bool {
        self.requested_or_received(hash) || self.sent_hashes.contains(hash)
    }

    fn try_relay_inventory_hash(inventory: &mut super::RelayInventory) -> IoResult<UInt256> {
        match inventory {
            super::RelayInventory::Block(block) => block.try_hash(),
            super::RelayInventory::Transaction(tx) => tx.try_hash(),
            super::RelayInventory::Extensible(ext) => ext.try_hash(),
        }
    }

    async fn relay_inv_hash(
        &mut self,
        inventory_type: InventoryType,
        hash: UInt256,
    ) -> ChannelResult<()> {
        // After a successful admission or periodic re-verification, even a
        // peer served earlier may still need this transaction. Never echo it
        // to the peer it came from or one we are fetching it from.
        if self.requested_or_received(&hash)
            || (inventory_type != InventoryType::Transaction && self.sent_hashes.contains(&hash))
        {
            return Ok(());
        }
        let inv = InvPayload::create(inventory_type, &[hash]);
        self.enqueue_message(NetworkMessage::new(ProtocolMessage::Inv(inv)))
            .await
    }

    fn dispatch_message_received(&self, message: &NetworkMessage) -> bool {
        self.local_node.with_message_handlers(|handlers| {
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
                    .remote_node_message_received_handler(&message_ref)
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
        connection: PeerConnection,
        endpoint: SocketAddr,
        local_endpoint: SocketAddr,
        local_version: VersionPayload,
        settings: Arc<ProtocolSettings>,
        config: ChannelsConfig,
        is_trusted: bool,
        inbound: bool,
    ) -> Self {
        let cache_capacity = config.max_known_hashes.max(1);
        let (reader, writer) = connection.into_split();
        let (global_inbound_bytes, global_inbound_notify) = local_node.inbound_budget();
        Self {
            system,
            local_node,
            reader: Some(reader),
            writer,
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
            handshake_notify: Arc::new(Notify::new()),
            reader_spawned: false,
            reader_tasks: TaskTracker::new(),
            reader_cancellation: CancellationToken::new(),
            known_hashes: HashSetCache::new(cache_capacity),
            expected_repeats: HashSetCache::new(cache_capacity),
            sent_hashes: HashSetCache::new(cache_capacity),
            pending_known_hashes: PendingKnownHashes::new(cache_capacity),
            bloom_filter: BloomFilterState::default(),
            timer_armed: false,
            handshake_deadline: None,
            stop_requested: false,
            last_block_index: 0,
            _last_height_sent: 0,
            message_queues: OutboundQueues::default(),
            sent_commands: CommandBitSet::default(),
            verack_received: false,
            ack_ready: true,
            last_sent: Instant::now(),
            batch_stats: OutboundBatchStats::default(),
            is_full_node: false,
            connected_at: Instant::now(),
            messages_received: 0,
            last_received: Instant::now(),
            last_received_command: None,
            inbound_queue: Arc::new(InboundQueueAccount::new(
                global_inbound_bytes,
                global_inbound_notify,
            )),
            query_tokens: PEER_QUERY_BURST,
            query_last_refill: Instant::now(),
            last_mempool_reply: None,
            reprocess_frontier: 0,
            requested_block_ranges: std::collections::VecDeque::new(),
            requested_block_hashes: HashSetCache::new(1024),
        }
    }

    /// Runs the remote-node session loop until disconnect, failure, or shutdown.
    #[allow(clippy::too_many_arguments)]
    pub async fn run(
        mut self,
        self_ref: PeerRef,
        parent: LocalNodeHandle,
        task_manager: TaskManagerHandle,
        mut rx: mpsc::Receiver<RemoteNodeCommand>,
        mut relay_rx: mpsc::Receiver<RelayOutcome>,
        shutdown: CancellationToken,
    ) {
        let mut teardown_guard = PeerTeardownGuard {
            active: true,
            peer_id: self_ref.id(),
            inbound: self.inbound,
            local_node: Arc::clone(&self.local_node),
            parent: parent.clone(),
            task_manager: task_manager.clone(),
        };

        let mut timer = tokio::time::interval_at(
            tokio::time::Instant::now() + timers::TIMER_INTERVAL,
            timers::TIMER_INTERVAL,
        );
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            if self.stop_requested {
                break;
            }
            let handshake_deadline = self.handshake_deadline;
            let batch_deadline = self.next_batch_deadline();

            let result = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                outcome = relay_rx.recv() => match outcome {
                    Some(outcome) => self.on_relay_outcome(&outcome).await,
                    None => Ok(()),
                },
                cmd = rx.recv() => match cmd {
                    Some(cmd) => self.handle_command(cmd, &self_ref, &parent).await,
                    None => break,
                },
                () = async {
                    match handshake_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.handshake_deadline = None;
                    if self.handshake_complete {
                        Ok(())
                    } else {
                        let error = NetworkError::timeout("handshake");
                        self.fail(&parent, error).await
                    }
                }
                () = async {
                    match batch_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => self.flush_queue().await,
                _ = timer.tick(), if self.timer_armed => self.on_timer(&parent).await,
            };

            if let Err(err) = result {
                warn!(
                    target: "neo",
                    endpoint = %self.endpoint,
                    error = %err,
                    "remote node loop error; stopping session"
                );
                break;
            }
        }

        self.teardown().await;
        teardown_guard.active = false;
        let peer_id = self_ref.id();
        let _ = task_manager.peer_terminated(peer_id).await;
        let _ = parent
            .send_peer(PeerCommand::ConnectionTerminated { peer_id })
            .await;
    }

    async fn on_inbound(
        &mut self,
        message: NetworkMessage,
        self_ref: &PeerRef,
        parent: &LocalNodeHandle,
    ) -> ChannelResult<()> {
        let weight = inbound_message_weight(&message);
        self.inbound_queue.release(weight);

        let command = message.command();
        self.messages_received += 1;
        self.last_received = Instant::now();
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
                    self.on_version(payload, self_ref, parent).await
                } else {
                    let error = NetworkError::ProtocolViolation {
                        peer: self.endpoint,
                        violation: "expected version payload".to_string(),
                    };
                    self.fail(parent, error).await
                }
            }
            HandshakeGateDecision::AcceptVerack => self.on_verack(self_ref).await,
            HandshakeGateDecision::AcceptProtocol => {
                self.forward_protocol(message, self_ref, parent).await
            }
            HandshakeGateDecision::Reject(reason) => {
                let error = NetworkError::ProtocolViolation {
                    peer: self.endpoint,
                    violation: reason.to_string(),
                };
                self.fail(parent, error).await
            }
        }
    }

    async fn on_version(
        &mut self,
        payload: VersionPayload,
        self_ref: &PeerRef,
        parent: &LocalNodeHandle,
    ) -> ChannelResult<()> {
        if payload.network != self.settings.network {
            // A node on another network (mainnet dialing a testnet port) is
            // misconfigured rather than hostile: drop it without scoring.
            let error = NetworkError::ConnectionError(format!(
                "network magic mismatch (expected {:#X}, received {:#X})",
                self.settings.network, payload.network
            ));
            return self.fail(parent, error).await;
        }

        {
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

            self.writer.compression_allowed =
                self.config.enable_compression && local_allows && remote_allows;
            self.writer.set_node_info();
        }

        let snapshot = self.build_snapshot(&payload);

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

        let (reply_tx, reply_rx) = oneshot::channel();
        if let Err(err) = parent.try_peer(PeerCommand::ConnectionEstablished {
            peer: self_ref.clone(),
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
            return self.fail(parent, error).await;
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
                return self.fail(parent, error).await;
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
                return self.fail(parent, error).await;
            }
        }

        debug!(target: "neo", endpoint = %self.endpoint, "sending verack after version");
        self.send_verack().await?;
        debug!(target: "neo", endpoint = %self.endpoint, "verack sent after version");
        Ok(())
    }

    async fn on_verack(&mut self, self_ref: &PeerRef) -> ChannelResult<()> {
        self.cancel_handshake_timeout();
        self.writer.set_state(ConnectionState::Ready);
        self.handshake_complete = true;
        self.handshake_done.store(true, Ordering::Release);
        self.handshake_notify.notify_waiters();
        self.verack_received = true;
        self.ack_ready = true;
        self.local_node
            .update_peer_height(&self.endpoint, self.last_block_index);
        self.local_node
            .reputation_tracker()
            .record_contribution(self.endpoint.ip(), PeerContribution::HandshakeSuccess)
            .await;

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
                .register_peer(self_ref.clone(), version)
        {
            warn!(target: "neo", error = %err, "failed to notify task manager about session registration");
        }

        self.flush_queue().await
    }

    async fn fail(&mut self, parent: &LocalNodeHandle, error: NetworkError) -> ChannelResult<()> {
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
            && let Err(err) = parent.try_peer(PeerCommand::ConnectionFailed {
                endpoint: self.endpoint,
            })
        {
            error!(target: "neo", error = %err, "failed to notify parent about connection failure");
        }
        self.stop_requested = true;
        Ok(())
    }

    /// Scores a fault committed by this peer; bans the address when its
    /// reputation has fallen below the threshold and terminates this session
    /// immediately once banned.
    async fn record_fault(&mut self, fault: PeerFault) {
        if self
            .local_node
            .penalize(self.endpoint.ip(), fault, self.is_trusted)
            .await
        {
            self.stop_requested = true;
        }
    }

    /// Acts on the verification verdict of an inventory this node relayed.
    ///
    /// The system layer tells the verdict back to the task that submitted the
    /// inventory, so it arrives here with the peer already known. A block that
    /// fails verification gets the peer scored and disconnected; the peer that
    /// delivered a block that passed is credited.
    async fn on_relay_outcome(&mut self, outcome: &RelayOutcome) -> ChannelResult<()> {
        if let Some(contribution) = relay_contribution(outcome.inventory_type, outcome.result) {
            self.local_node
                .reward(self.endpoint.ip(), contribution)
                .await;
            return Ok(());
        }

        if should_forget_rejected_relay_hash(outcome.inventory_type, outcome.result) {
            self.known_hashes.remove(&outcome.hash);
            if let Err(err) = self.system.task_manager().forget_hash(outcome.hash) {
                warn!(
                    target: "neo",
                    endpoint = %self.endpoint,
                    inventory_type = ?outcome.inventory_type,
                    hash = %outcome.hash,
                    result = %outcome.result,
                    error = %err,
                    "failed to release hash from task manager after rejected relay outcome"
                );
            }
            if outcome.inventory_type == InventoryType::Block
                && let Some(block_index) = outcome.block_index
                && let Err(err) = self
                    .system
                    .task_manager()
                    .release_block_heights(vec![block_index])
            {
                warn!(
                    target: "neo",
                    endpoint = %self.endpoint,
                    block_index,
                    hash = %outcome.hash,
                    result = %outcome.result,
                    error = %err,
                    "failed to release rejected block height from task manager"
                );
            }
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
        self.stop_requested = true;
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
            .unwrap_or(0);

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

fn should_forget_rejected_relay_hash(inventory_type: InventoryType, result: VerifyResult) -> bool {
    if inventory_type == InventoryType::Block && result == VerifyResult::UnableToVerify {
        // Future blocks parked in `cache.unverified` return `UnableToVerify`;
        // forgetting them here triggers tight fast-sync re-download loops.
        return false;
    }
    matches!(
        inventory_type,
        InventoryType::Block | InventoryType::Transaction | InventoryType::Extensible
    ) && !matches!(
        result,
        VerifyResult::Succeed | VerifyResult::AlreadyExists | VerifyResult::AlreadyInPool
    )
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
    match inventory_type {
        InventoryType::Block if content_rejected => Some(PeerFault::InvalidBlock),
        // Penalize peers flooding clearly invalid transactions (never benign
        // timing/duplicate/capacity verdicts such as Expired, AlreadyInPool, OutOfMemory).
        InventoryType::Transaction
            if matches!(
                result,
                VerifyResult::InvalidSignature
                    | VerifyResult::InvalidScript
                    | VerifyResult::OverSize
            ) =>
        {
            Some(PeerFault::InvalidTransaction)
        }
        // Extensible payloads (dBFT, StateService, etc.) are routinely rejected on
        // valid block boundaries (late/early windows or validator rotation). Matching
        // C# TaskManager (`rr.Inventory is Block && rr.Result == VerifyResult.Invalid`),
        // never disconnect or ban peers for rejected extensible payloads.
        _ => None,
    }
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

struct PeerTeardownGuard {
    active: bool,
    peer_id: crate::p2p::PeerId,
    inbound: bool,
    local_node: Arc<LocalNode>,
    parent: LocalNodeHandle,
    task_manager: TaskManagerHandle,
}

impl Drop for PeerTeardownGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if self.inbound {
            self.local_node
                .release_inbound_slot(&self.peer_id.to_string());
        }
        let _ = self.task_manager.try_peer_terminated(self.peer_id);
        let _ = self.parent.try_peer(PeerCommand::ConnectionTerminated {
            peer_id: self.peer_id,
        });
    }
}
