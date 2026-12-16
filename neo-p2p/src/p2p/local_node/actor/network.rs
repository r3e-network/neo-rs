//! Network listener, UPnP discovery, seed resolution, and remote node spawning for `LocalNodeActor`.

use super::super::*;
use super::LocalNodeActor;

impl LocalNodeActor {
    pub(super) async fn spawn_remote(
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

        let connection = Arc::new(std::sync::Mutex::new(Some(
            crate::p2p::PeerConnection::from_channels_config(stream, remote, inbound, &config),
        )));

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

    pub(super) async fn need_more_peers(
        &mut self,
        _ctx: &mut ActorContext,
        count: usize,
    ) -> ActorResult {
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

    pub(super) async fn resolve_seed_endpoints(&self) -> Vec<SocketAddr> {
        let mut endpoints = Vec::with_capacity(self.state.seed_list().len() * 2);
        for entry in self.state.seed_list() {
            let seed = entry.trim();
            if seed.is_empty() {
                continue;
            }

            match tokio::time::timeout(std::time::Duration::from_secs(5), lookup_host(seed)).await {
                Ok(Ok(iter)) => {
                    for addr in iter {
                        endpoints.push(addr);
                    }
                }
                Ok(Err(error)) => {
                    warn!(target: "neo", seed = %entry, error = %error, "failed to resolve seed");
                }
                Err(_) => {
                    warn!(target: "neo", seed = %entry, "timed out resolving seed endpoint");
                }
            }
        }
        endpoints
    }

    pub(super) fn requeue_endpoint(&mut self, endpoint: SocketAddr) {
        self.peer.add_unconnected_peers([endpoint]);
    }

    /// C# `Peer.OnStart` UPnP setup. `UPnP` does blocking UDP and
    /// `reqwest::blocking` I/O, which panics on a Tokio worker, so it runs on the
    /// blocking pool and the external address comes back as a message. The
    /// tracked wrapper is cancelled on stop; the blocking call ends within the
    /// UPnP timeouts and its result is then dropped.
    #[cfg(feature = "upnp")]
    pub(super) fn start_upnp(&mut self, ctx: &ActorContext) {
        let Some(port) = self.peer.claim_upnp_setup() else {
            return;
        };
        let actor_ref = ctx.self_ref();
        self.spawn_background(async move {
            let outcome = tokio::task::spawn_blocking(move || {
                use crate::upnp::UPnP;
                if !UPnP::discover() {
                    return None;
                }
                let external =
                    UPnP::get_external_ip().and_then(|ip| ip.trim().parse::<IpAddr>().ok());
                let _ = UPnP::forward_port(i32::from(port), "TCP", "NEO Tcp");
                external
            })
            .await;
            match outcome {
                Ok(Some(address)) => {
                    if let Err(err) = actor_ref.tell(LocalNodeCommand::UpnpExternalAddress {
                        address,
                    }) {
                        warn!(target: "neo", error = %err, "failed to deliver UPnP external address");
                    }
                }
                Ok(None) => {}
                Err(err) => warn!(target: "neo", error = %err, "UPnP setup task failed"),
            }
        });
    }

    pub(super) fn start_listener(&mut self, ctx: &ActorContext) {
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
