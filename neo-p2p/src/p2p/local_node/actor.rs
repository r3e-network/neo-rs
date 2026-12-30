//
// actor.rs - LocalNodeActor implementation
//

use super::state::LocalNode;
use super::*;
use crate::p2p::validate_peer_endpoint;
use std::future::Future;
use tokio::time::timeout;

mod network;
pub(super) use network::bind_p2p_listener;

/// Task responsible for orchestrating peer management, mirroring C# `LocalNode` behaviour.
#[derive(Debug)]
pub struct LocalNodeActor {
    pub(super) state: Arc<LocalNode>,
    pub(super) peer: PeerState,
    pub(super) listener_cancellation: Option<CancellationToken>,
    /// Tracked background tasks (connection attempts, remote sessions, reputation updates).
    pub(super) spawned_tasks: TaskTracker,
    /// Cancellation signal for tracked tasks during shutdown.
    pub(super) task_cancellation: CancellationToken,
    /// Connect requests received before Configure; replayed once Configure arrives.
    pub(super) deferred_connects: Vec<(SocketAddr, bool)>,
    /// Last time expired/idle reputation entries were pruned.
    pub(super) last_reputation_cleanup: std::time::Instant,
    /// Set when a fatal listener bind error requests loop exit.
    pub(super) stop_requested: bool,
}

impl LocalNodeActor {
    /// Creates a new local node controller wrapping the provided shared state.
    pub fn new(state: Arc<LocalNode>) -> Self {
        let peer = PeerState::new(state.port());
        Self {
            state,
            peer,
            listener_cancellation: None,
            spawned_tasks: TaskTracker::new(),
            task_cancellation: CancellationToken::new(),
            deferred_connects: Vec::new(),
            last_reputation_cleanup: std::time::Instant::now(),
            stop_requested: false,
        }
    }

    pub(super) async fn handle_peer_command(
        &mut self,
        command: PeerCommand,
        self_handle: &LocalNodeHandle,
    ) -> ChannelResult<()> {
        match command {
            PeerCommand::Configure {
                config,
                prebound_listener,
            } => {
                self.peer.configure(config);
                #[cfg(feature = "upnp")]
                self.start_upnp(self_handle);
                self.state.apply_channels_config(self.peer.config());
                self.start_listener(self_handle, prebound_listener);
                // Process any connect requests that arrived before Configure.
                let deferred = std::mem::take(&mut self.deferred_connects);
                for (endpoint, is_trusted) in deferred {
                    if !self.state.is_ip_banned(&endpoint.ip()) {
                        self.begin_tracked_connect(self_handle, endpoint, is_trusted);
                    }
                }
                self.handle_peer_timer(self_handle).await
            }
            PeerCommand::AddPeers { endpoints } => {
                self.peer.add_unconnected_peers(endpoints);
                Ok(())
            }
            PeerCommand::Connect {
                endpoint,
                is_trusted,
            } => {
                if !self.peer.is_configured() {
                    self.deferred_connects.push((endpoint, is_trusted));
                    return Ok(());
                }
                if self.state.is_ip_banned(&endpoint.ip()) {
                    debug!(
                        target: "neo",
                        endpoint = %endpoint,
                        "ignoring connect request to a banned address"
                    );
                    return Ok(());
                }
                self.begin_tracked_connect(self_handle, endpoint, is_trusted);
                Ok(())
            }
            PeerCommand::ConnectionEstablished {
                peer,
                snapshot,
                is_trusted,
                inbound,
                version,
                reply,
            } => {
                debug!(
                    target: "neo",
                    remote = %snapshot.remote_address,
                    inbound,
                    start_height = snapshot.last_block_index,
                    listen_port = snapshot.listen_tcp_port,
                    "processing connection establishment request"
                );

                let slot_key = peer.label();

                // SECURITY: Validate peer endpoint before allowing connection
                if let Err(reason) = validate_peer_endpoint(&snapshot.remote_address) {
                    debug!(
                        target: "neo",
                        remote = %snapshot.remote_address,
                        reason = %reason,
                        "connection rejected: invalid endpoint"
                    );
                    if inbound {
                        self.state.release_inbound_slot(&slot_key);
                    }
                    let _ = reply.send(false);
                    return Ok(());
                }

                // Keep the inbound reservation held across policy check and
                // registration; `allow_new_connection_for_peer` excludes this
                // peer's own reservation and `register_remote_node_with_direction`
                // consumes it atomically under `registry.write()`.
                let allowed = self.state.allow_new_connection_for_peer(
                    &snapshot,
                    &version,
                    is_trusted,
                    inbound.then_some(slot_key.as_str()),
                );
                if allowed {
                    let registered =
                        self.peer
                            .register_connection(peer.clone(), &snapshot, is_trusted, inbound);
                    if !registered {
                        debug!(
                            target: "neo",
                            remote = %snapshot.remote_address,
                            "connection rejected because peer limits are reached"
                        );
                        if inbound {
                            self.state.release_inbound_slot(&slot_key);
                        } else {
                            self.state.clear_pending(&snapshot.remote_address);
                        }
                        let _ = reply.send(false);
                        return Ok(());
                    }
                    self.state.register_remote_node_with_direction(
                        peer,
                        snapshot.clone(),
                        version.clone(),
                        inbound,
                    );
                    self.state.add_peer(
                        snapshot.remote_address,
                        Some(snapshot.listen_tcp_port),
                        version.version,
                        snapshot.services,
                        snapshot.last_block_index,
                    );

                    let _ = reply.send(true);
                } else {
                    debug!(
                        target: "neo",
                        remote = %snapshot.remote_address,
                        "connection rejected based on local node policy"
                    );
                    if inbound {
                        self.state.release_inbound_slot(&slot_key);
                    } else {
                        self.state.clear_pending(&snapshot.remote_address);
                    }
                    let _ = reply.send(false);
                }
                Ok(())
            }
            PeerCommand::ConnectionFailed { endpoint } => {
                // A failed dial or a handshake that did not complete is not
                // evidence of misbehaviour (offline seed, slow network, local
                // policy refusal), so it only releases the bookkeeping. Faults
                // are scored where they are observed, in `RemoteNode::fail`.
                self.release_pending(endpoint, false);
                Ok(())
            }
            PeerCommand::ConnectionTerminated { peer_id } => self.handle_terminated(peer_id),
            PeerCommand::QueryConnectingPeers { reply } => {
                let _ = reply.send(self.peer.connecting_endpoints());
                Ok(())
            }
        }
    }

    pub(super) fn handle_local_command(
        &mut self,
        command: LocalNodeCommand,
        self_handle: &LocalNodeHandle,
    ) -> ChannelResult<()> {
        match command {
            LocalNodeCommand::AddPeer {
                remote_address,
                listener_tcp_port,
                version,
                services,
                last_block_index,
            } => {
                self.state.add_peer(
                    remote_address,
                    listener_tcp_port,
                    version,
                    services,
                    last_block_index,
                );
            }
            LocalNodeCommand::UpdatePeerHeight {
                remote_address,
                last_block_index,
            } => {
                self.state
                    .update_peer_height(&remote_address, last_block_index);
            }
            LocalNodeCommand::RemovePeer {
                remote_address,
                reply,
            } => {
                let removed = self.state.remove_peer(&remote_address);
                let _ = reply.send(removed);
            }
            LocalNodeCommand::BanPeer {
                ip,
                duration,
                reason,
                reply,
            } => {
                self.state.ban_peer(ip, duration, reason);
                // Left alone, a session that is already established stays up
                // and the ban would only bite on the peer's next attempt.
                // Match on the canonical ban key (IPv6 /64 prefix) so sibling
                // sessions in the same banned /64 are evicted immediately.
                let banned_key = crate::p2p::peer_policy::ban_key_ip(ip);
                for entry in self.state.remote_entries() {
                    if crate::p2p::peer_policy::ban_key_ip(entry.snapshot.remote_address.ip())
                        == banned_key
                    {
                        let _ = entry.peer.try_send(RemoteNodeCommand::Disconnect {
                            reason: "banned".to_string(),
                            fault: None,
                        });
                    }
                }
                let _ = reply.send(());
            }
            LocalNodeCommand::DisconnectIp { ip, reason } => {
                let ip = LocalNode::normalize_ip_addr(ip);
                for entry in self.state.remote_entries() {
                    if LocalNode::normalize_ip_addr(entry.snapshot.remote_address.ip()) == ip {
                        let _ = entry.peer.try_send(RemoteNodeCommand::Disconnect {
                            reason: reason.clone(),
                            fault: None,
                        });
                    }
                }
            }
            LocalNodeCommand::RebootstrapSeeds => {
                let seeds = self.state.seed_list();
                let state = Arc::clone(&self.state);
                let handle = self_handle.clone();
                let cancel = self.task_cancellation.clone();
                self.spawned_tasks.spawn(async move {
                    if cancel.is_cancelled() {
                        return;
                    }
                    let mut endpoints = Vec::new();
                    for raw in seeds {
                        let seed = raw.trim();
                        if seed.is_empty() {
                            continue;
                        }
                        if let Ok(resolved) = tokio::net::lookup_host(seed).await {
                            for addr in resolved {
                                if !state.is_ip_banned(&addr.ip()) {
                                    endpoints.push(addr);
                                }
                            }
                        }
                    }
                    if endpoints.is_empty() {
                        return;
                    }
                    let selected: Vec<SocketAddr> = endpoints
                        .into_iter()
                        .take(MAX_COUNT_FROM_SEED_LIST)
                        .collect();
                    let _ = handle.try_peer(PeerCommand::AddPeers {
                        endpoints: selected.clone(),
                    });
                    for endpoint in selected {
                        let _ = handle.try_peer(PeerCommand::Connect {
                            endpoint,
                            is_trusted: false,
                        });
                    }
                });
            }
            LocalNodeCommand::GetPeers { reply } => {
                let peers = self.state.get_peers();
                let _ = reply.send(peers);
            }
            LocalNodeCommand::GetOutboundPeers { reply } => {
                let peers = self.state.outbound_peers();
                let _ = reply.send(peers);
            }
            LocalNodeCommand::GetRemoteNodes { reply } => {
                let nodes = self.state.remote_nodes();
                let _ = reply.send(nodes);
            }
            LocalNodeCommand::PeerCount { reply } => {
                let count = self.state.connected_peers_count();
                let _ = reply.send(count);
            }
            LocalNodeCommand::GetInstance { reply } => {
                let _ = reply.send(self.state.clone());
            }
            LocalNodeCommand::RelayDirectly {
                mut inventory,
                block_index,
            } => {
                self.state.record_relay(&inventory);
                self.send_inventory_to_peers(&mut inventory, block_index, true);
            }
            LocalNodeCommand::SendDirectly {
                mut inventory,
                block_index,
            } => {
                self.state.record_send(&inventory);
                self.send_inventory_to_peers(&mut inventory, block_index, false);
            }
            LocalNodeCommand::BroadcastInv {
                inventory_type,
                hashes,
            } => {
                for group in crate::p2p::payloads::inv_payload::InvPayload::create_group(
                    inventory_type,
                    hashes,
                ) {
                    let message = crate::p2p::messages::NetworkMessage::new(
                        crate::p2p::ProtocolMessage::Inv(group),
                    )
                    .with_shared_wire_cache();
                    if self.state.broadcast_history_enabled()
                        && let Ok(frame) = message.to_wire_frame(false)
                    {
                        self.state.record_direct_bytes(frame.into_vec());
                    }
                    for entry in self.state.remote_entries() {
                        if let Err(error) = entry
                            .peer
                            .try_send(RemoteNodeCommand::Send(message.clone()))
                        {
                            warn!(
                                target: "neo",
                                remote = %entry.snapshot.remote_address,
                                %error,
                                "failed to broadcast inv to peer"
                            );
                        }
                    }
                }
            }
            LocalNodeCommand::UnconnectedCount { reply } => {
                let count = self.peer.unconnected_count();
                let _ = reply.send(count);
            }
            LocalNodeCommand::GetUnconnectedPeers { reply } => {
                let peers = self.peer.unconnected_peers();
                let _ = reply.send(peers);
            }
            LocalNodeCommand::AddUnconnectedPeers { endpoints } => {
                self.peer.add_unconnected_peers(endpoints);
            }
            LocalNodeCommand::InboundTcpAccepted {
                stream,
                remote,
                local,
                reserved_peer,
            } => {
                // SECURITY: Validate peer endpoint and ban list before consuming rate limits.
                if let Err(reason) = crate::p2p::validate_peer_endpoint(&remote) {
                    debug!(
                        target: "neo",
                        remote = %remote,
                        reason = %reason,
                        "inbound connection rejected: invalid endpoint"
                    );
                    return Ok(());
                }
                if self.state.is_ip_banned(&remote.ip()) {
                    debug!(
                        target: "neo",
                        remote = %remote,
                        reason = "peer is banned",
                        "inbound connection rejected by security policy"
                    );
                    return Ok(());
                }
                if reserved_peer.is_none() {
                    if let Err(reason) = self.state.validate_inbound_connection(&remote) {
                        debug!(
                            target: "neo",
                            remote = %remote,
                            reason = %reason,
                            "inbound connection rejected by security policy"
                        );
                        return Ok(());
                    }
                } else if !self.state.check_inbound_rate_limit() {
                    debug!(
                        target: "neo",
                        remote = %remote,
                        reason = "rate limit exceeded",
                        "inbound connection rejected by security policy"
                    );
                    return Ok(());
                }

                self.spawn_remote(
                    self_handle,
                    stream,
                    remote,
                    local,
                    false,
                    true,
                    reserved_peer,
                )?;
            }
            LocalNodeCommand::OutboundTcpConnected {
                stream,
                endpoint,
                local,
                is_trusted,
            } => {
                if let Err(error) = self.spawn_remote(
                    self_handle,
                    stream,
                    endpoint,
                    local,
                    is_trusted,
                    false,
                    None,
                ) {
                    warn!(
                        target: "neo",
                        endpoint = %endpoint,
                        is_trusted,
                        %error,
                        "failed to spawn remote actor for outbound connection"
                    );
                    self.release_pending(endpoint, !is_trusted);
                }
            }
            LocalNodeCommand::OutboundTcpFailed {
                endpoint,
                is_trusted: _,
                error,
                timed_out,
                permission_denied,
            } => {
                if timed_out {
                    warn!(
                        target: "neo",
                        endpoint = %endpoint,
                        timeout_secs = TCP_CONNECTION_TIMEOUT.as_secs(),
                        "connection attempt timed out"
                    );
                } else if permission_denied {
                    error!(
                        target: "neo",
                        endpoint = %endpoint,
                        error = %error,
                        "permission denied opening outbound connection; not retrying"
                    );
                } else {
                    debug!(
                        target: "neo",
                        endpoint = %endpoint,
                        error = %error,
                        "connection attempt failed"
                    );
                }
                self.release_pending(endpoint, false);
            }
            #[cfg(feature = "upnp")]
            LocalNodeCommand::UpnpExternalAddress { address } => {
                self.peer.add_local_address(address);
            }
        }
        Ok(())
    }

    pub(super) async fn handle_peer_timer(
        &mut self,
        self_handle: &LocalNodeHandle,
    ) -> ChannelResult<()> {
        const REPUTATION_CLEANUP_INTERVAL: Duration = Duration::from_secs(60);

        // Expired terms are dead weight; dropping them here bounds the list.
        self.state.cleanup_expired_bans();

        if self.last_reputation_cleanup.elapsed() >= REPUTATION_CLEANUP_INTERVAL {
            self.last_reputation_cleanup = std::time::Instant::now();
            let tracker = self.state.reputation_tracker();
            self.spawn_background(async move {
                tracker
                    .cleanup_old_entries(crate::p2p::peer_policy::REPUTATION_ENTRY_MAX_AGE)
                    .await;
            });
        }

        let deficit = self.peer.connection_deficit();
        if deficit == 0 {
            return Ok(());
        }

        if self.peer.connecting_capacity() == 0 {
            return Ok(());
        }

        // Only request more peers when the unconnected pool is empty.
        if self.peer.unconnected_count() == 0 {
            self.need_more_peers(MAX_COUNT_FROM_SEED_LIST).await?;
        }

        let targets = self.peer.take_connect_targets(deficit);
        let mut initiated = 0usize;
        for endpoint in targets {
            if self.state.is_ip_banned(&endpoint.ip()) {
                debug!(
                    target: "neo",
                    endpoint = %endpoint,
                    "skipping connect target with a banned address"
                );
                continue;
            }
            // Rejected connect attempts are dropped, not requeued.
            if self.begin_tracked_connect(self_handle, endpoint, false) {
                initiated += 1;
            }
        }

        let remaining = deficit.saturating_sub(initiated);
        if remaining > 0 {
            for endpoint in self.peer.collect_due_retry_peers(remaining) {
                if self.state.is_ip_banned(&endpoint.ip()) {
                    continue;
                }
                self.begin_tracked_connect(self_handle, endpoint, false);
            }
        }

        Ok(())
    }

    pub(super) fn handle_terminated(&mut self, peer_id: PeerId) -> ChannelResult<()> {
        // SECURITY: Free the slot reserved when an inbound connection was
        // accepted. Registered peers already released theirs at registration
        // time, so this fires for connections that never completed the
        // handshake (timeout, disconnect, protocol error).
        let slot_key = peer_id.to_string();
        if self.state.release_inbound_slot(&slot_key) {
            debug!(
                target: "neo",
                peer = %slot_key,
                "released pre-Version inbound connection slot"
            );
        }

        let peer_conn = self.peer.unregister_connection(peer_id);
        let was_pending = peer_conn
            .as_ref()
            .is_some_and(|(_, ep)| self.state.is_pending(ep));
        let unregistered_remote = self.state.unregister_remote_node(peer_id);
        if let Some((_, remote_endpoint)) = peer_conn {
            if unregistered_remote.is_none() {
                self.state.remove_peer_if_unowned(&remote_endpoint);
            }
            if !self.state.has_remote_peer(&remote_endpoint) {
                self.state.clear_pending(&remote_endpoint);
            }
            if was_pending {
                self.requeue_endpoint(remote_endpoint);
            }
        }
        Ok(())
    }

    /// Begins an outbound connect and records it as pending, folding the
    /// begin-connect/track/queue triplet shared by every connect entry point.
    fn begin_tracked_connect(
        &mut self,
        self_handle: &LocalNodeHandle,
        endpoint: SocketAddr,
        is_trusted: bool,
    ) -> bool {
        if self.state.is_pending(&endpoint) || !self.peer.begin_connect(endpoint, is_trusted) {
            return false;
        }
        self.state.track_pending(endpoint);
        self.queue_outbound_connect(self_handle, endpoint, is_trusted);
        true
    }

    /// Releases pending bookkeeping for `endpoint`, optionally requeueing it
    /// for another connect attempt.
    fn release_pending(&mut self, endpoint: SocketAddr, requeue: bool) {
        self.peer.connection_failed(endpoint);
        self.state.clear_pending(&endpoint);
        if requeue {
            self.requeue_endpoint(endpoint);
        }
    }

    fn queue_outbound_connect(
        &mut self,
        self_handle: &LocalNodeHandle,
        endpoint: SocketAddr,
        is_trusted: bool,
    ) {
        let local_handle = self_handle.clone();
        self.spawn_background(async move {
            match timeout(TCP_CONNECTION_TIMEOUT, TcpStream::connect(endpoint)).await {
                Ok(Ok(stream)) => {
                    if let Err(err) = stream.set_nodelay(true) {
                        warn!(target: "neo", endpoint = %endpoint, error = %err, "failed to enable TCP_NODELAY");
                    }

                    let local = stream
                        .local_addr()
                        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));

                    if let Err(err) = local_handle.tell(LocalNodeCommand::OutboundTcpConnected {
                        stream,
                        endpoint,
                        local,
                        is_trusted,
                    }) {
                        warn!(
                            target: "neo",
                            endpoint = %endpoint,
                            error = %err,
                            "failed to enqueue outbound connect success"
                        );
                    }
                }
                Ok(Err(error)) => {
                    let permission_denied = error.kind() == ErrorKind::PermissionDenied;
                    if let Err(err) = local_handle.tell(LocalNodeCommand::OutboundTcpFailed {
                        endpoint,
                        is_trusted,
                        error: error.to_string(),
                        timed_out: false,
                        permission_denied,
                    }) {
                        warn!(
                            target: "neo",
                            endpoint = %endpoint,
                            error = %err,
                            "failed to enqueue outbound connect failure"
                        );
                    }
                }
                Err(_) => {
                    if let Err(err) = local_handle.tell(LocalNodeCommand::OutboundTcpFailed {
                        endpoint,
                        is_trusted,
                        error: format!(
                            "connection attempt timed out after {}s",
                            TCP_CONNECTION_TIMEOUT.as_secs()
                        ),
                        timed_out: true,
                        permission_denied: false,
                    }) {
                        warn!(
                            target: "neo",
                            endpoint = %endpoint,
                            error = %err,
                            "failed to enqueue outbound connect timeout"
                        );
                    }
                }
            }
        });
    }

    fn spawn_background<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let cancel = self.task_cancellation.child_token();
        // Detached tracked task: dropping the handle (rather than awaiting)
        // is intentional; the tracker owns shutdown.
        drop(self.spawned_tasks.spawn(async move {
            tokio::select! {
                () = cancel.cancelled() => {}
                () = task => {}
            }
        }));
    }

    pub(super) async fn stop_background_tasks(&mut self) {
        self.task_cancellation.cancel();
        self.spawned_tasks.close();
        if tokio::time::timeout(BACKGROUND_TASK_SHUTDOWN_TIMEOUT, self.spawned_tasks.wait())
            .await
            .is_err()
        {
            warn!(
                target: "neo",
                "timed out waiting for local node background tasks to stop"
            );
        }
    }

    fn send_inventory_to_peers(
        &self,
        inventory: &mut RelayInventory,
        block_index: Option<u32>,
        restrict_block_height: bool,
    ) {
        let block_height = if restrict_block_height && let RelayInventory::Block(block) = inventory
        {
            Some(block_index.unwrap_or_else(|| block.index()))
        } else {
            None
        };

        let relay_target = if restrict_block_height {
            let inventory_type = inventory.inventory_type();
            let tx_accounts: Option<Arc<[neo_primitives::UInt160]>> =
                if let RelayInventory::Transaction(tx) = inventory {
                    Some(
                        tx.signers()
                            .iter()
                            .map(|signer| signer.account)
                            .collect::<Vec<_>>()
                            .into(),
                    )
                } else {
                    None
                };
            let hash = match inventory {
                RelayInventory::Block(block) => block.try_hash(),
                RelayInventory::Transaction(tx) => tx.try_hash(),
                RelayInventory::Extensible(ext) => ext.try_hash(),
            };
            match hash {
                Ok(hash) => Some((inventory_type, hash, tx_accounts)),
                Err(error) => {
                    warn!(
                        target: "neo",
                        ?inventory_type,
                        %error,
                        "inventory hash computation failed, dropping relay"
                    );
                    return;
                }
            }
        } else {
            None
        };

        let (shared_direct_msg, shared_direct_tx) = if relay_target.is_none() {
            match inventory {
                RelayInventory::Block(block) => (
                    Some(
                        crate::p2p::messages::NetworkMessage::new(
                            crate::p2p::ProtocolMessage::Block(block.as_ref().clone()),
                        )
                        .with_shared_wire_cache(),
                    ),
                    None,
                ),
                RelayInventory::Extensible(payload) => (
                    Some(
                        crate::p2p::messages::NetworkMessage::new(
                            crate::p2p::ProtocolMessage::Extensible(payload.clone()),
                        )
                        .with_shared_wire_cache(),
                    ),
                    None,
                ),
                RelayInventory::Transaction(tx) => (
                    None,
                    Some(
                        crate::p2p::messages::NetworkMessage::new(
                            crate::p2p::ProtocolMessage::Transaction(tx.clone()),
                        )
                        .with_shared_wire_cache(),
                    ),
                ),
            }
        } else {
            (None, None)
        };

        for entry in self.state.remote_entries() {
            // For blocks, optionally skip peers that already have this block height.
            if let Some(target_index) = block_height
                && entry.last_block_index() >= target_index
            {
                continue;
            }

            let command = if let Some((inventory_type, hash, ref tx_accounts)) = relay_target {
                // Relay: send INV announcement carrying only (inventory_type, hash) so the
                // payload is never cloned per peer and the hash is computed once.
                RemoteNodeCommand::RelayHash {
                    inventory_type,
                    hash,
                    tx_accounts: tx_accounts.clone(),
                }
            } else if let Some(ref message) = shared_direct_msg {
                // Direct send for Block/Extensible: share one lazy wire-frame cache across peers.
                RemoteNodeCommand::SendFullNode(message.clone())
            } else if let Some(ref message) = shared_direct_tx {
                // Direct send for Transaction: each peer applies its own bloom filter while
                // sharing one lazy wire-frame cache across matching peers.
                RemoteNodeCommand::SendFilteredTx(message.clone())
            } else {
                RemoteNodeCommand::SendInventory {
                    inventory: inventory.clone(),
                }
            };

            if let Err(error) = entry.peer.try_send(command) {
                warn!(
                    target: "neo",
                    remote = %entry.snapshot.remote_address,
                    %error,
                    "failed to send inventory to peer"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests;
