//! Network listener, UPnP discovery, seed resolution, and remote node spawning for `LocalNodeActor`.

use super::super::*;
use super::LocalNodeActor;

impl LocalNodeActor {
    pub(super) fn spawn_remote(
        &mut self,
        self_handle: &LocalNodeHandle,
        stream: TcpStream,
        remote: SocketAddr,
        local: SocketAddr,
        is_trusted: bool,
        inbound: bool,
        reserved_peer: Option<(crate::p2p::PeerId, InboundSlotGuard)>,
    ) -> ChannelResult<()> {
        let config = self.peer.config().clone();
        let (peer_id, mut slot_guard) = match reserved_peer {
            Some((id, guard)) => (id, Some(guard)),
            None => (crate::p2p::allocate_peer_id(), None),
        };
        let slot_key = peer_id.to_string();

        let version_payload = self.state.version_payload();
        let settings = self.state.settings();
        let Some(system_context) = self.state.system_context() else {
            warn!(target: "neo", "system context missing when spawning remote node");
            return Ok(());
        };

        // SECURITY: Reserve a connection slot *before* the frame buffers, reader
        // task, and remote node task are created. Connections that withhold the
        // `version` message previously consumed all of those resources without
        // counting against `max_connections` / `max_connections_per_address`.
        if inbound && slot_guard.is_none() {
            if let Err(reason) = self.state.try_reserve_inbound_slot(&slot_key, remote) {
                debug!(
                    target: "neo",
                    endpoint = %remote,
                    reason = %reason,
                    "inbound connection rejected: no connection slot available"
                );
                return Ok(());
            }
            slot_guard = Some(InboundSlotGuard::new(
                Arc::clone(&self.state),
                slot_key.clone(),
            ));
        }

        let connection =
            crate::p2p::PeerConnection::from_channels_config(stream, remote, inbound, &config);
        let task_manager = system_context.task_manager();
        let remote_node = RemoteNode::new(
            Arc::clone(&system_context),
            Arc::clone(&self.state),
            connection,
            remote,
            local,
            version_payload,
            settings,
            config,
            is_trusted,
            inbound,
        );

        let (tx, rx) = mpsc::channel(crate::p2p::runtime::PEER_MAILBOX_CAPACITY);
        let (relay_tx, relay_rx) = mpsc::channel(crate::p2p::runtime::PEER_RELAY_CAPACITY);
        let peer_ref = PeerRef::new(peer_id, tx, relay_tx);
        let parent = self_handle.clone();
        let peer_cancel = self.task_cancellation.child_token();
        let run_ref = peer_ref.clone();
        // Transfer slot ownership to PeerTeardownGuard inside `remote_node.run`.
        if let Some(ref mut guard) = slot_guard {
            guard.disarm();
        }
        drop(self.spawned_tasks.spawn(async move {
            remote_node
                .run(run_ref, parent, task_manager, rx, relay_rx, peer_cancel)
                .await;
        }));

        if let Err(err) = peer_ref.try_send(RemoteNodeCommand::StartProtocol) {
            warn!(target: "neo", endpoint = %remote, error = %err, "failed to start protocol");
            if inbound {
                self.state.release_inbound_slot(&slot_key);
            } else {
                self.release_pending(remote, true);
            }
        }
        Ok(())
    }

    pub(super) async fn need_more_peers(&mut self, count: usize) -> ChannelResult<()> {
        if count == 0 {
            return Ok(());
        }

        // Respect the caller-supplied count instead of silently overriding it
        // with MAX_COUNT_FROM_SEED_LIST, which made the `count` parameter
        // misleading. The sole call site already passes MAX_COUNT_FROM_SEED_LIST.
        let requested = count;

        if self.peer.connected_count() > 0 {
            // Keep normal address discovery, including its intranet filters.
            trace!(target: "neo", requested, "requesting additional peers from network");
            let message = NetworkMessage::new(ProtocolMessage::GetAddr).with_shared_wire_cache();
            for entry in self.state.remote_entries() {
                if let Err(error) = entry
                    .peer
                    .try_send(RemoteNodeCommand::Send(message.clone()))
                {
                    warn!(
                        target: "neo",
                        remote = %entry.snapshot.remote_address,
                        %error,
                        "failed to request peers from remote node"
                    );
                }
            }
            // An anchor may be our only connection after a restart. GetAddr
            // cannot supply other loopback ports. Only use numeric endpoints
            // explicitly configured here, never hostnames or peer adverts.
            let numeric_seeds = self
                .state
                .seed_list()
                .into_iter()
                .filter_map(|s| s.trim().parse::<SocketAddr>().ok());
            self.peer.replenish_loopback_seeds(numeric_seeds, requested);
            return Ok(());
        }

        // No connected peers -- fall back to seed list.
        let seeds = self.resolve_seed_endpoints().await;
        if seeds.is_empty() {
            warn!(target: "neo", "no seeds available to satisfy peer request");
            return Ok(());
        }
        self.peer.set_seed_endpoints(seeds.iter().copied());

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
        let seeds: Vec<String> = self
            .state
            .seed_list()
            .into_iter()
            .map(|entry| entry.trim().to_string())
            .filter(|seed| !seed.is_empty())
            .collect();
        if seeds.is_empty() {
            return Vec::new();
        }
        // Resolve all seeds concurrently under a single bounded timeout instead
        // of awaiting 5 s * N seeds sequentially on the LocalNodeActor loop.
        let lookups = seeds.into_iter().map(|seed| async move {
            match tokio::time::timeout(std::time::Duration::from_secs(5), lookup_host(&seed)).await
            {
                Ok(Ok(iter)) => iter.collect::<Vec<_>>(),
                Ok(Err(error)) => {
                    warn!(target: "neo", seed = %seed, error = %error, "failed to resolve seed");
                    Vec::new()
                }
                Err(_) => {
                    warn!(target: "neo", seed = %seed, "timed out resolving seed endpoint");
                    Vec::new()
                }
            }
        });
        let results = futures::future::join_all(lookups).await;
        results.into_iter().flatten().collect()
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
    pub(super) fn start_upnp(&mut self, self_handle: &LocalNodeHandle) {
        let Some(port) = self.peer.claim_upnp_setup() else {
            return;
        };
        let local_handle = self_handle.clone();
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
                    if let Err(err) = local_handle.tell(LocalNodeCommand::UpnpExternalAddress {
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

    pub(super) fn start_listener(
        &mut self,
        self_handle: &LocalNodeHandle,
        prebound_listener: Option<StdTcpListener>,
    ) {
        if let Some(cancel) = self.listener_cancellation.take() {
            cancel.cancel();
        }

        let Some(endpoint) = self.peer.config().tcp else {
            return;
        };

        // Prefer the listener pre-bound synchronously in `LocalNodeHandle::configure`
        // so bind failures surface immediately to startup.
        let std_listener = match prebound_listener {
            Some(listener) => listener,
            None => match bind_p2p_listener(endpoint) {
                Ok(listener) => listener,
                Err(error) => {
                    error!(target: "neo", endpoint = %endpoint, %error, "failed to bind TCP listener; local node will stop");
                    self.stop_requested = true;
                    return;
                }
            },
        };
        std_listener.set_nonblocking(true).unwrap_or_else(
            |err| warn!(target: "neo", error = %err, "failed to set listener non-blocking"),
        );

        let listener = match TcpListener::from_std(std_listener) {
            Ok(l) => l,
            Err(err) => {
                error!(target: "neo", %err, "failed to convert std listener to tokio; local node will stop");
                self.stop_requested = true;
                return;
            }
        };
        let local_handle = self_handle.clone();
        let state = Arc::clone(&self.state);
        let listener_cancellation = self.task_cancellation.child_token();
        self.listener_cancellation = Some(listener_cancellation.clone());
        self.spawn_background(async move {
            loop {
                tokio::select! {
                    () = listener_cancellation.cancelled() => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, remote)) => {
                                // Reserve a slot immediately in the accept loop so a
                                // SYN/connect flood cannot fill the 65,536-slot shared
                                // LocalNode control mailbox or race past per-IP/subnet caps.
                                if state.is_ip_banned(&remote.ip())
                                    || crate::p2p::validate_peer_endpoint(&remote).is_err()
                                {
                                    drop(stream);
                                    continue;
                                }
                                let peer_id = crate::p2p::allocate_peer_id();
                                let slot_key = peer_id.to_string();
                                if state.try_reserve_inbound_slot(&slot_key, remote).is_err() {
                                    drop(stream);
                                    continue;
                                }
                                let slot_guard =
                                    InboundSlotGuard::new(Arc::clone(&state), slot_key);
                                let local = stream.local_addr().unwrap_or(endpoint);
                                if let Err(err) = stream.set_nodelay(true) {
                                    warn!(target: "neo", endpoint = %remote, error = %err, "failed to enable TCP_NODELAY for inbound connection");
                                }
                                if let Err(err) = local_handle.tell(LocalNodeCommand::InboundTcpAccepted {
                                    stream,
                                    remote,
                                    local,
                                    reserved_peer: Some((peer_id, slot_guard)),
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

pub(in crate::p2p::local_node) fn bind_p2p_listener(
    endpoint: SocketAddr,
) -> std::io::Result<StdTcpListener> {
    if !endpoint.is_ipv6() {
        return StdTcpListener::bind(endpoint);
    }
    let socket = socket2::Socket::new(
        socket2::Domain::IPV6,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    // Enable dual-stack reception where supported by the OS.
    let _ = socket.set_only_v6(false);
    let _ = socket.set_reuse_address(true);
    socket.bind(&endpoint.into())?;
    socket.listen(1024)?;
    Ok(StdTcpListener::from(socket))
}

#[cfg(test)]
mod listener_tests {
    use super::*;

    #[test]
    fn bind_p2p_listener_supports_ipv4_and_ipv6_loopback() {
        let v4: SocketAddr = "127.0.0.1:0".parse().expect("v4 addr");
        let l4 = bind_p2p_listener(v4).expect("bind v4");
        assert!(l4.local_addr().expect("local v4").is_ipv4());

        let v6: SocketAddr = "[::1]:0".parse().expect("v6 addr");
        if let Ok(l6) = bind_p2p_listener(v6) {
            assert!(l6.local_addr().expect("local v6").is_ipv6());
        }
    }

    #[tokio::test]
    async fn local_node_configure_fails_fast_when_tcp_port_is_occupied() {
        let occupied = StdTcpListener::bind("127.0.0.1:0").expect("occupy port");
        let addr = occupied.local_addr().expect("local addr");
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let handle = LocalNodeHandle::new(tx);
        let cfg = ChannelsConfig {
            tcp: Some(addr),
            ..Default::default()
        };
        let err = handle
            .configure(cfg)
            .expect_err("occupied port must fail synchronously");
        assert!(err.contains("failed to bind P2P TCP listener"), "{err}");
    }
}
