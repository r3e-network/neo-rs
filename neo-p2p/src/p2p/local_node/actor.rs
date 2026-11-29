//
// actor.rs - LocalNodeActor implementation
//

use super::state::LocalNode;
use super::*;
use crate::p2p::validate_peer_endpoint;
use std::future::Future;
use tokio::time::timeout;

/// Actor responsible for orchestrating peer management, mirroring C# `LocalNode` behaviour.
pub struct LocalNodeActor {
    pub(super) state: Arc<LocalNode>,
    pub(super) peer: PeerState,
    pub(super) listener_cancellation: Option<CancellationToken>,
    /// Tracked background tasks (connection attempts, reputation updates).
    pub(super) spawned_tasks: TaskTracker,
    /// Cancellation signal for tracked tasks during actor shutdown.
    pub(super) task_cancellation: CancellationToken,
    /// Connect requests received before Configure; replayed once Configure arrives.
    pub(super) deferred_connects: Vec<(SocketAddr, bool)>,
}

impl LocalNodeActor {
    /// Creates a new actor wrapping the provided shared state.
    pub fn new(state: Arc<LocalNode>) -> Self {
        let peer = PeerState::new(state.port());
        Self {
            state,
            peer,
            listener_cancellation: None,
            spawned_tasks: TaskTracker::new(),
            task_cancellation: CancellationToken::new(),
            deferred_connects: Vec::new(),
        }
    }

    pub(super) async fn handle_peer_command(
        &mut self,
        command: PeerCommand,
        ctx: &mut ActorContext,
    ) -> ActorResult {
        match command {
            PeerCommand::Configure { config } => {
                self.peer.configure(config, ctx);
                self.state.apply_channels_config(self.peer.config());
                self.start_listener(ctx);
                // Process any connect requests that arrived before Configure.
                let deferred = std::mem::take(&mut self.deferred_connects);
                for (endpoint, is_trusted) in deferred {
                    if !self.state.is_ip_banned(&endpoint.ip()) {
                        self.begin_tracked_connect(ctx, endpoint, is_trusted);
                    }
                }
                self.handle_peer_timer(ctx).await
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
                self.begin_tracked_connect(ctx, endpoint, is_trusted);
                Ok(())
            }
            PeerCommand::ConnectionEstablished {
                actor,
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

                // SECURITY: Validate peer endpoint before allowing connection
                if let Err(reason) = validate_peer_endpoint(&snapshot.remote_address) {
                    debug!(
                        target: "neo",
                        remote = %snapshot.remote_address,
                        reason = %reason,
                        "connection rejected: invalid endpoint"
                    );
                    let _ = reply.send(false);
                    return Ok(());
                }

                // SECURITY: Convert the reservation taken when the inbound TCP
                // connection was accepted into an established slot. It is
                // released before the policy check so the caps do not
                // double-count this connection, and the slot is re-taken by the
                // peer registry if registration succeeds.
                if inbound {
                    self.state.release_inbound_slot(&actor.path().to_string());
                }

                let allowed = self.state.allow_new_connection(&snapshot, &version);
                if allowed {
                    let registered =
                        self.peer
                            .register_connection(actor.clone(), &snapshot, is_trusted, ctx);
                    if !registered {
                        debug!(
                            target: "neo",
                            remote = %snapshot.remote_address,
                            "connection rejected because peer limits are reached"
                        );
                        if !inbound {
                            self.state.clear_pending(&snapshot.remote_address);
                        }
                        let _ = reply.send(false);
                        return Ok(());
                    }
                    self.state.register_remote_node(
                        actor.clone(),
                        snapshot.clone(),
                        version.clone(),
                    );
                    self.state.add_peer(
                        snapshot.remote_address,
                        Some(snapshot.listen_tcp_port),
                        version.version,
                        snapshot.services,
                        snapshot.last_block_index,
                    );

                    // SECURITY: Bank handshake credit before any fault can be
                    // attributed; the score still decays and is capped.
                    let tracker = self.state.reputation_tracker();
                    let ip = snapshot.remote_address.ip();
                    self.spawn_background(async move {
                        tracker
                            .record_contribution(ip, PeerContribution::HandshakeSuccess)
                            .await;
                    });

                    let _ = reply.send(true);
                } else {
                    debug!(
                        target: "neo",
                        remote = %snapshot.remote_address,
                        "connection rejected based on local node policy"
                    );
                    if !inbound {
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
            PeerCommand::ConnectionTerminated { actor } => self.handle_terminated(actor, ctx).await,
            PeerCommand::QueryConnectingPeers { reply } => {
                let _ = reply.send(self.peer.connecting_endpoints());
                Ok(())
            }
        }
    }

    pub(super) async fn handle_local_command(
        &mut self,
        command: LocalNodeCommand,
        ctx: &mut ActorContext,
    ) -> ActorResult {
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
                let ip = LocalNode::normalize_ip_addr(ip);
                for entry in self.state.remote_entries() {
                    if LocalNode::normalize_ip_addr(entry.snapshot.remote_address.ip()) == ip {
                        let _ = entry.actor.tell(RemoteNodeCommand::Disconnect {
                            reason: "banned".to_string(),
                            fault: None,
                        });
                    }
                }
                let _ = reply.send(());
            }
            LocalNodeCommand::GetPeers { reply } => {
                let peers = self.state.get_peers();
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
                inventory,
                block_index,
            } => {
                self.state.record_relay(&inventory);
                self.send_inventory_to_peers(&inventory, block_index, true);
            }
            LocalNodeCommand::SendDirectly {
                inventory,
                block_index,
            } => {
                self.state.record_send(&inventory);
                self.send_inventory_to_peers(&inventory, block_index, false);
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
            } => {
                // SECURITY: Validate inbound connection against rate limits and bans
                if let Err(reason) = self.state.validate_inbound_connection(&remote) {
                    debug!(
                        target: "neo",
                        remote = %remote,
                        reason = %reason,
                        "inbound connection rejected by security policy"
                    );
                    // Connection will be dropped when stream goes out of scope
                    return Ok(());
                }

                // SECURITY: Validate peer endpoint
                if let Err(reason) = crate::p2p::validate_peer_endpoint(&remote) {
                    debug!(
                        target: "neo",
                        remote = %remote,
                        reason = %reason,
                        "inbound connection rejected: invalid endpoint"
                    );
                    return Ok(());
                }

                self.spawn_remote(ctx, stream, remote, local, false, true)
                    .await?;
            }
            LocalNodeCommand::OutboundTcpConnected {
                stream,
                endpoint,
                local,
                is_trusted,
            } => {
                if let Err(error) = self
                    .spawn_remote(ctx, stream, endpoint, local, is_trusted, false)
                    .await
                {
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
        }
        Ok(())
    }

    pub(super) async fn handle_peer_timer(&mut self, ctx: &mut ActorContext) -> ActorResult {
        // Expired terms are dead weight; dropping them here bounds the list.
        self.state.cleanup_expired_bans();

        let deficit = self.peer.connection_deficit();
        if deficit == 0 {
            return Ok(());
        }

        if self.peer.connecting_capacity() == 0 {
            return Ok(());
        }

        // Only request more peers when the unconnected pool is empty.
        if self.peer.unconnected_count() == 0 {
            self.need_more_peers(ctx, MAX_COUNT_FROM_SEED_LIST).await?;
        }

        let targets = self.peer.take_connect_targets(deficit);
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
            self.begin_tracked_connect(ctx, endpoint, false);
        }

        Ok(())
    }

    pub(super) async fn handle_terminated(
        &mut self,
        actor: ActorRef,
        ctx: &mut ActorContext,
    ) -> ActorResult {
        if let Err(error) = ctx.unwatch(&actor) {
            trace!(target: "neo", error = %error, "failed to unwatch remote node");
        }

        // SECURITY: Free the slot reserved when an inbound connection was
        // accepted. Registered peers already released theirs at registration
        // time, so this fires for connections that never completed the
        // handshake (timeout, disconnect, protocol error).
        let path_key = actor.path().to_string();
        if self.state.release_inbound_slot(&path_key) {
            debug!(
                target: "neo",
                actor = %path_key,
                "released pre-Version inbound connection slot"
            );
        }

        if let Some((_, remote_endpoint)) = self.peer.unregister_connection(&actor) {
            let was_pending = self.state.is_pending(&remote_endpoint);
            self.state.remove_peer(&remote_endpoint);
            self.state.clear_pending(&remote_endpoint);
            if was_pending {
                self.requeue_endpoint(remote_endpoint);
            }
        }

        self.state.unregister_remote_node(&actor);
        Ok(())
    }

    /// Begins an outbound connect and records it as pending, folding the
    /// begin-connect/track/queue triplet shared by every connect entry point.
    fn begin_tracked_connect(
        &mut self,
        ctx: &ActorContext,
        endpoint: SocketAddr,
        is_trusted: bool,
    ) {
        if !self.peer.begin_connect(endpoint, is_trusted) || self.state.is_pending(&endpoint) {
            return;
        }
        self.state.track_pending(endpoint);
        self.queue_outbound_connect(ctx, endpoint, is_trusted);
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
        ctx: &ActorContext,
        endpoint: SocketAddr,
        is_trusted: bool,
    ) {
        let actor = ctx.self_ref();
        self.spawn_background(async move {
            match timeout(TCP_CONNECTION_TIMEOUT, TcpStream::connect(endpoint)).await {
                Ok(Ok(stream)) => {
                    if let Err(err) = stream.set_nodelay(true) {
                        warn!(target: "neo", endpoint = %endpoint, error = %err, "failed to enable TCP_NODELAY");
                    }

                    let local = stream
                        .local_addr()
                        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));

                    if let Err(err) = actor.tell(LocalNodeCommand::OutboundTcpConnected {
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
                    if let Err(err) = actor.tell(LocalNodeCommand::OutboundTcpFailed {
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
                    if let Err(err) = actor.tell(LocalNodeCommand::OutboundTcpFailed {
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
        inventory: &RelayInventory,
        block_index: Option<u32>,
        restrict_block_height: bool,
    ) {
        for entry in self.state.remote_entries() {
            // For blocks, optionally skip peers that already have this block height.
            if restrict_block_height && let RelayInventory::Block(block) = inventory {
                let target_index = block_index.unwrap_or(block.index());
                if entry.snapshot.last_block_index >= target_index {
                    continue;
                }
            }

            let command = if restrict_block_height {
                // Relay: send INV announcement so the peer can request via GETDATA.
                RemoteNodeCommand::RelayInventory(inventory.clone())
            } else {
                // Direct send: push the full payload immediately.
                RemoteNodeCommand::SendInventory {
                    inventory: inventory.clone(),
                }
            };

            if let Err(error) = entry.actor.tell(command) {
                warn!(
                    target: "neo",
                    remote = %entry.snapshot.remote_address,
                    %error,
                    "failed to send inventory to peer"
                );
            }
        }
    }

    async fn spawn_remote(
        &mut self,
        ctx: &mut ActorContext,
        stream: TcpStream,
        remote: SocketAddr,
        local: SocketAddr,
        is_trusted: bool,
        inbound: bool,
    ) -> ActorResult {
        let config = self.peer.config().clone();
        let actor_name = format!("remote-{:016x}", neo_primitives::random::random_u64());

        let version_payload = self.state.version_payload();
        let settings = self.state.settings();
        let Some(system_context) = self.state.system_context() else {
            warn!(target: "neo", "system context missing when spawning remote node");
            return Ok(());
        };

        // SECURITY: Reserve a connection slot *before* the frame buffers, reader
        // task, and remote node actor are created. Connections that withhold the
        // `version` message previously consumed all of those resources without
        // counting against `max_connections` / `max_connections_per_address`.
        if inbound && let Err(reason) = self.state.try_reserve_inbound_slot(&actor_name, remote) {
            debug!(
                target: "neo",
                endpoint = %remote,
                reason = %reason,
                "inbound connection rejected: no connection slot available"
            );
            return Ok(());
        }

        let connection = Arc::new(Mutex::new(
            crate::p2p::PeerConnection::from_channels_config(stream, remote, inbound, &config),
        ));

        let props = RemoteNode::props(
            Arc::clone(&system_context),
            Arc::clone(&self.state),
            Arc::clone(&connection),
            remote,
            local,
            version_payload,
            settings,
            config,
            is_trusted,
            inbound,
        );

        match ctx.actor_of(props, actor_name.clone()) {
            Ok(actor) => {
                if inbound {
                    // Re-key the reservation onto the actor path so every
                    // teardown path can find and release it.
                    let path_key = actor.path().to_string();
                    self.state.rename_inbound_slot(&actor_name, &path_key);
                    // The slot must never outlive the connection: watch the actor
                    // even before registration so handshake timeouts, disconnects
                    // and protocol errors all release it via `handle_terminated`.
                    if let Err(err) = ctx.watch(&actor) {
                        warn!(
                            target: "neo",
                            endpoint = %remote,
                            error = %err,
                            "failed to watch inbound remote node; dropping connection"
                        );
                        self.state.release_inbound_slot(&path_key);
                        if let Err(stop_err) = ctx.stop(&actor) {
                            warn!(
                                target: "neo",
                                endpoint = %remote,
                                error = %stop_err,
                                "failed to stop untracked inbound remote node"
                            );
                        }
                        return Ok(());
                    }
                }
                if let Err(err) = actor.tell(RemoteNodeCommand::StartProtocol) {
                    warn!(target: "neo", endpoint = %remote, error = %err, "failed to start protocol");
                    if inbound {
                        self.state.release_inbound_slot(&actor.path().to_string());
                    }
                    if !inbound {
                        self.release_pending(remote, true);
                    }
                }
                Ok(())
            }
            Err(err) => {
                warn!(target: "neo", endpoint = %remote, error = %err, "failed to spawn remote node actor");
                if inbound {
                    self.state.release_inbound_slot(&actor_name);
                }
                if !inbound {
                    self.release_pending(remote, true);
                }
                Ok(())
            }
        }
    }

    async fn need_more_peers(&mut self, _ctx: &mut ActorContext, count: usize) -> ActorResult {
        if count == 0 {
            return Ok(());
        }

        // Respect the caller-supplied count instead of silently overriding it
        // with MAX_COUNT_FROM_SEED_LIST, which made the `count` parameter
        // misleading. The sole call site already passes MAX_COUNT_FROM_SEED_LIST.
        let requested = count;

        if self.peer.connected_count() > 0 {
            // When we already have connected peers, rely on GetAddr only.
            trace!(target: "neo", requested, "requesting additional peers from network");
            let message = NetworkMessage::new(ProtocolMessage::GetAddr);
            for entry in self.state.remote_entries() {
                if let Err(error) = entry.actor.tell(RemoteNodeCommand::Send(message.clone())) {
                    warn!(
                        target: "neo",
                        remote = %entry.snapshot.remote_address,
                        %error,
                        "failed to request peers from remote node"
                    );
                }
            }
            return Ok(());
        }

        // No connected peers -- fall back to seed list.
        let seeds = self.resolve_seed_endpoints().await;
        if seeds.is_empty() {
            warn!(target: "neo", "no seeds available to satisfy peer request");
            return Ok(());
        }

        let mut rng = thread_rng();
        let selection: Vec<_> = seeds
            .iter()
            .copied()
            .choose_multiple(&mut rng, requested.min(seeds.len()));

        if selection.is_empty() {
            return Ok(());
        }

        self.peer.add_unconnected_peers(selection);
        Ok(())
    }

    async fn resolve_seed_endpoints(&self) -> Vec<SocketAddr> {
        let mut endpoints = Vec::with_capacity(self.state.seed_list().len() * 2);
        for entry in self.state.seed_list() {
            let seed = entry.trim();
            if seed.is_empty() {
                continue;
            }

            match lookup_host(seed).await {
                Ok(iter) => {
                    for addr in iter {
                        endpoints.push(addr);
                    }
                }
                Err(error) => {
                    warn!(target: "neo", seed = %entry, error = %error, "failed to resolve seed");
                }
            }
        }
        endpoints
    }

    fn requeue_endpoint(&mut self, endpoint: SocketAddr) {
        self.peer.add_unconnected_peers([endpoint]);
    }

    fn start_listener(&mut self, ctx: &ActorContext) {
        if let Some(cancel) = self.listener_cancellation.take() {
            cancel.cancel();
        }

        let Some(endpoint) = self.peer.config().tcp else {
            return;
        };

        // Bind synchronously to detect errors early and avoid silent listener failures.
        let std_listener = match StdTcpListener::bind(endpoint) {
            Ok(listener) => listener,
            Err(error) => {
                error!(target: "neo", endpoint = %endpoint, %error, "failed to bind TCP listener; local node will stop");
                if let Err(err) = ctx.stop_self() {
                    warn!(target: "neo", error = %err, "failed to stop local node after bind error");
                }
                return;
            }
        };
        std_listener.set_nonblocking(true).unwrap_or_else(
            |err| warn!(target: "neo", error = %err, "failed to set listener non-blocking"),
        );

        let listener = match TcpListener::from_std(std_listener) {
            Ok(l) => l,
            Err(err) => {
                error!(target: "neo", %err, "failed to convert std listener to tokio; local node will stop");
                if let Err(e) = ctx.stop_self() {
                    warn!(target: "neo", error = %e, "failed to stop local node after listener conversion error");
                }
                return;
            }
        };
        let actor_ref = ctx.self_ref();
        let listener_cancellation = self.task_cancellation.child_token();
        self.listener_cancellation = Some(listener_cancellation.clone());
        self.spawn_background(async move {
            loop {
                tokio::select! {
                    () = listener_cancellation.cancelled() => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, remote)) => {
                                let local = stream.local_addr().unwrap_or(endpoint);
                                if let Err(err) = stream.set_nodelay(true) {
                                    warn!(target: "neo", endpoint = %remote, error = %err, "failed to enable TCP_NODELAY for inbound connection");
                                }
                                if let Err(err) = actor_ref.tell(LocalNodeCommand::InboundTcpAccepted {
                                    stream,
                                    remote,
                                    local,
                                }) {
                                    warn!(target: "neo", error = %err, "failed to enqueue inbound connection");
                                }
                            }
                            Err(error) => {
                                warn!(target: "neo", error = %error, "failed to accept inbound connection");
                                tokio::select! {
                                    () = listener_cancellation.cancelled() => break,
                                    () = tokio::time::sleep(Duration::from_millis(200)) => {}
                                }
                            }
                        }
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resolve_seed_endpoints_delegates_to_standard_socket_parser() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = Arc::new(LocalNode::new(settings, 10333, "/agent".to_string()));
        node.set_seed_list([
            " [::1]:20333 ".to_string(),
            "127.0.0.1".to_string(),
            String::new(),
            "  ".to_string(),
        ]);

        let actor = LocalNodeActor::new(node);
        let endpoints = actor.resolve_seed_endpoints().await;

        assert_eq!(endpoints, vec!["[::1]:20333".parse().unwrap()]);
    }

    #[tokio::test]
    async fn stop_background_tasks_cancels_tracked_background_tasks() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = Arc::new(LocalNode::new(settings, 10333, "/agent".to_string()));
        let mut actor = LocalNodeActor::new(node);

        actor.spawn_background(async {
            std::future::pending::<()>().await;
        });

        tokio::time::timeout(Duration::from_millis(200), actor.stop_background_tasks())
            .await
            .expect("tracked background task did not stop promptly");
        assert!(actor.task_cancellation.is_cancelled());
    }
}
