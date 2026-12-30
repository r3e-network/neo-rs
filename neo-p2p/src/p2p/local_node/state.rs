//
// state.rs - LocalNode state management
//

use super::*;
use crate::p2p::{
    BASE_BAN_DURATION, BanEntry, BanList, DEFAULT_REPUTATION_THRESHOLD, InboundRateLimiter,
    PeerContribution, PeerFault, PeerReputationTracker,
};
use neo_primitives::time_provider::unix_secs;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use tokio::sync::Notify;

mod connections;
pub use connections::InboundSlotGuard;
#[derive(Debug)]
pub(super) struct RemoteActorEntry {
    pub(super) peer: PeerRef,
    pub(super) snapshot: RemoteNodeSnapshot,
    pub(super) last_block_index: AtomicU32,
    pub(super) last_activity_secs: AtomicU64,
    pub(super) version: VersionPayload,
    pub(super) inbound: bool,
}

impl RemoteActorEntry {
    #[inline]
    pub(super) fn last_block_index(&self) -> u32 {
        self.last_block_index.load(Ordering::Relaxed)
    }

    pub(super) fn live_snapshot(&self) -> RemoteNodeSnapshot {
        let mut snap = self.snapshot.clone();
        snap.last_block_index = self.last_block_index.load(Ordering::Relaxed);
        snap.timestamp = self.last_activity_secs.load(Ordering::Relaxed);
        snap
    }
}

/// Represents the local node in the P2P network (mirrors C# Neo.Network.P2P.LocalNode).
#[derive(Debug)]
pub struct LocalNode {
    /// Runtime protocol settings shared with the wider system.
    settings: Arc<ProtocolSettings>,
    /// Last applied channel configuration (parity with C# LocalNode.Config).
    config: RwLock<ChannelsConfig>,
    /// Random nonce identifying this node instance.
    pub nonce: u32,
    /// User agent advertised during version handshake.
    pub user_agent: String,
    /// Listening port for inbound connections.
    port: RwLock<u16>,
    /// Supported node capabilities.
    capabilities: Arc<RwLock<Vec<NodeCapability>>>,
    /// Connected peers keyed by their remote socket address.
    peers: Arc<RwLock<HashMap<SocketAddr, RemoteNodeSnapshot>>>,
    /// SECURITY: Index of peer addresses by IP for O(1) connection-per-IP lookups.
    /// This prevents DoS attacks where checking max_connections_per_address was O(n).
    peers_by_ip: Arc<RwLock<HashMap<IpAddr, HashSet<SocketAddr>>>>,
    /// Remote node sessions keyed by their unique [`PeerId`].
    remote_nodes: Arc<RwLock<HashMap<PeerId, Arc<RemoteActorEntry>>>>,
    /// Secondary endpoint-to-[`PeerId`] index for O(1) height updates.
    remote_peer_ids: Arc<RwLock<HashMap<SocketAddr, PeerId>>>,
    /// History of broadcast operations for diagnostics/testing.
    broadcasts: Arc<RwLock<std::collections::VecDeque<BroadcastEvent>>>,
    /// Seed addresses configured via protocol settings.
    seed_list: Arc<RwLock<Vec<String>>>,
    /// Pending outbound connection attempts keyed by endpoint.
    pending_connections: Arc<RwLock<HashSet<SocketAddr>>>,
    /// SECURITY: Inbound connections accepted at the TCP layer but not yet
    /// registered, i.e. still waiting for the peer's `version` message. Each
    /// entry holds a connection slot so a peer cannot dodge the connection
    /// caps by withholding the handshake; keyed by remote node actor path so
    /// the reservation can be released when that actor terminates.
    pending_inbound: Arc<RwLock<HashMap<String, SocketAddr>>>,
    /// Shared system context providing access to global actors/services.
    system_context: RwLock<Option<Arc<dyn P2PContext>>>,
    /// SECURITY: Rate limiter for inbound connections to prevent DoS attacks.
    inbound_rate_limiter: RwLock<InboundRateLimiter>,
    /// SECURITY: Ban list for misbehaving peers.
    ban_list: RwLock<BanList>,
    /// SECURITY: Peer reputation tracker for identifying good/bad peers.
    reputation_tracker: Arc<PeerReputationTracker>,
    /// Shared inbound queued-byte counter across all peers attached to this local node.
    inbound_queued_bytes: Arc<AtomicUsize>,
    /// Wakes peer reader tasks blocked on the global inbound queued-byte cap.
    inbound_budget_notify: Arc<Notify>,
    /// Instance-scoped inbound message-received callback registry.
    message_handlers: Arc<crate::p2p::remote_node::MessageHandlerRegistry>,
}

impl PeerManagerService for LocalNode {
    fn peer_count(&self) -> usize {
        self.peers.read().len()
    }
}

impl LocalNode {
    /// Protocol version advertised in the version payload.
    pub const PROTOCOL_VERSION: u32 = 0;

    /// Creates a new local node matching the behaviour of the C# constructor.
    pub fn new(settings: Arc<ProtocolSettings>, port: u16, user_agent: String) -> Self {
        Self {
            settings,
            config: RwLock::new(ChannelsConfig::default()),
            nonce: neo_primitives::random::random_u32(),
            user_agent,
            port: RwLock::new(port),
            capabilities: Arc::new(RwLock::new(vec![
                NodeCapability::tcp_server(port),
                NodeCapability::full_node(0),
            ])),
            peers: Arc::new(RwLock::new(HashMap::new())),
            peers_by_ip: Arc::new(RwLock::new(HashMap::new())),
            remote_nodes: Arc::new(RwLock::new(HashMap::new())),
            remote_peer_ids: Arc::new(RwLock::new(HashMap::new())),
            broadcasts: Arc::new(RwLock::new(std::collections::VecDeque::new())),
            seed_list: Arc::new(RwLock::new(Vec::new())),
            pending_connections: Arc::new(RwLock::new(HashSet::new())),
            pending_inbound: Arc::new(RwLock::new(HashMap::new())),
            system_context: RwLock::new(None),
            inbound_rate_limiter: RwLock::new(InboundRateLimiter::default()),
            ban_list: RwLock::new(BanList::new()),
            reputation_tracker: Arc::new(PeerReputationTracker::new()),
            inbound_queued_bytes: Arc::new(AtomicUsize::new(0)),
            inbound_budget_notify: Arc::new(Notify::new()),
            message_handlers: Arc::new(crate::p2p::remote_node::MessageHandlerRegistry::new()),
        }
    }

    /// Registers an inbound message-received handler scoped to this `LocalNode` instance.
    pub fn register_message_received_handler(
        &self,
        handler: Arc<dyn crate::p2p::events::MessageReceivedHandler + Send + Sync>,
    ) -> crate::p2p::remote_node::MessageHandlerSubscription {
        self.message_handlers.register(handler)
    }

    pub(crate) fn with_message_handlers<T>(
        &self,
        f: impl FnMut(&[crate::p2p::remote_node::MessageHandlerEntry]) -> T,
    ) -> T {
        self.message_handlers.with_handlers(f)
    }

    #[cfg(test)]
    pub(crate) fn reset_message_handlers(&self) {
        self.message_handlers.reset();
    }

    /// Returns the shared per-node inbound byte counter and wake notifier.
    pub(crate) fn inbound_budget(&self) -> (Arc<AtomicUsize>, Arc<Notify>) {
        (
            Arc::clone(&self.inbound_queued_bytes),
            Arc::clone(&self.inbound_budget_notify),
        )
    }

    /// Adds a capability to the node.
    pub fn add_capability(&self, capability: NodeCapability) {
        self.capabilities.write().push(capability);
    }

    /// Returns the number of connected peers.
    pub fn connected_peers_count(&self) -> usize {
        self.read_peers().len()
    }

    /// Adds or updates a connected peer snapshot.
    /// SECURITY: Also maintains the peers_by_ip index for O(1) connection-per-IP lookups.
    pub fn add_peer(
        &self,
        remote_address: SocketAddr,
        listener_tcp_port: Option<u16>,
        version: u32,
        services: u64,
        last_block_index: u32,
    ) {
        let timestamp = unix_secs();
        let listen_tcp_port = listener_tcp_port.unwrap_or(0);
        let remote_ip = Self::normalize_ip(remote_address);

        let mut peers = self.write_peers();
        let is_new = !peers.contains_key(&remote_address);

        peers
            .entry(remote_address)
            .and_modify(|snapshot| snapshot.touch(last_block_index, timestamp))
            .or_insert_with(|| RemoteNodeSnapshot {
                remote_address,
                remote_port: remote_address.port(),
                listen_tcp_port,
                last_block_index,
                version,
                services,
                timestamp,
            });

        // SECURITY: Maintain IP index for O(1) lookups
        if is_new {
            drop(peers); // Release peers lock before acquiring peers_by_ip lock
            let mut by_ip = self.peers_by_ip.write();
            by_ip.entry(remote_ip).or_default().insert(remote_address);
        }
    }

    /// Updates the last known block height for the specified peer.
    pub fn update_peer_height(&self, remote_address: &SocketAddr, last_block_index: u32) {
        let timestamp = unix_secs();
        if let Some(peer_id) = self.remote_peer_ids.read().get(remote_address).copied()
            && let Some(entry) = self.read_remote_nodes().get(&peer_id)
        {
            entry
                .last_block_index
                .fetch_max(last_block_index, Ordering::Relaxed);
            entry.last_activity_secs.store(timestamp, Ordering::Relaxed);
            return;
        }
        if let Some(snapshot) = self.write_peers().get_mut(remote_address) {
            snapshot.touch(last_block_index, timestamp);
        }
    }

    /// Removes a peer from the local registry.
    /// SECURITY: Also maintains the peers_by_ip index for O(1) connection-per-IP lookups.
    pub fn remove_peer(&self, address: &SocketAddr) -> bool {
        let removed = self.write_peers().remove(address).is_some();

        // SECURITY: Maintain IP index for O(1) lookups
        if removed {
            let remote_ip = Self::normalize_ip(*address);
            let mut by_ip = self.peers_by_ip.write();
            if let Some(addrs) = by_ip.get_mut(&remote_ip) {
                addrs.remove(address);
                if addrs.is_empty() {
                    by_ip.remove(&remote_ip);
                }
            }
        }

        removed
    }

    /// Returns the list of connected peer endpoints.
    pub fn get_peers(&self) -> Vec<SocketAddr> {
        self.read_peers().keys().copied().collect()
    }

    /// Returns endpoints for currently connected outbound peer sessions only.
    pub fn outbound_peers(&self) -> Vec<SocketAddr> {
        self.remote_nodes
            .read()
            .values()
            .filter(|entry| !entry.inbound)
            .map(|entry| entry.snapshot.remote_address)
            .collect()
    }

    /// Returns detailed snapshots of connected peers, mirroring the data exposed by C# RemoteNode.
    pub fn remote_nodes(&self) -> Vec<RemoteNodeSnapshot> {
        let live: HashMap<SocketAddr, (u32, u64)> = self
            .remote_nodes
            .read()
            .values()
            .map(|entry| {
                (
                    entry.snapshot.remote_address,
                    (
                        entry.last_block_index.load(Ordering::Relaxed),
                        entry.last_activity_secs.load(Ordering::Relaxed),
                    ),
                )
            })
            .collect();
        self.read_peers()
            .values()
            .cloned()
            .map(|mut snapshot| {
                if let Some(&(height, ts)) = live.get(&snapshot.remote_address) {
                    snapshot.touch(height, ts);
                }
                snapshot
            })
            .collect()
    }

    pub(super) fn remote_entries(&self) -> Vec<Arc<RemoteActorEntry>> {
        self.remote_nodes.read().values().cloned().collect()
    }

    /// Returns snapshots for remote peers tracked by the local node.
    pub fn remote_snapshots(&self) -> Vec<RemoteNodeSnapshot> {
        self.remote_nodes
            .read()
            .values()
            .map(|entry| entry.live_snapshot())
            .collect()
    }

    /// Returns the maximum reported block height across connected peers.
    pub fn max_peer_block_height(&self) -> u32 {
        self.remote_nodes
            .read()
            .values()
            .map(|entry| entry.last_block_index())
            .max()
            .unwrap_or(0)
    }

    /// Records a relay broadcast (mirrors LocalNode.OnRelayDirectly semantics).
    pub fn record_relay(&self, inventory: &RelayInventory) {
        if self.config.read().broadcast_history_limit == 0 {
            return;
        }
        self.record_broadcast(BroadcastEvent::Relay(inventory.to_bytes()));
    }

    /// Records a direct send broadcast.
    pub fn record_send(&self, inventory: &RelayInventory) {
        if self.config.read().broadcast_history_limit == 0 {
            return;
        }
        self.record_broadcast(BroadcastEvent::Direct(inventory.to_bytes()));
    }

    /// Returns whether broadcast history tracking is enabled.
    #[inline]
    #[must_use]
    pub fn broadcast_history_enabled(&self) -> bool {
        self.config.read().broadcast_history_limit > 0
    }

    /// Records raw serialized direct broadcast bytes when history tracking is enabled.
    pub fn record_direct_bytes(&self, bytes: Vec<u8>) {
        if self.config.read().broadcast_history_limit == 0 {
            return;
        }
        self.record_broadcast(BroadcastEvent::Direct(bytes));
    }

    /// Returns the captured broadcast history.
    pub fn broadcast_history(&self) -> Vec<BroadcastEvent> {
        self.broadcasts.read().iter().cloned().collect()
    }

    /// Replaces the seed list used when requesting new peers.
    pub fn set_seed_list<S>(&self, seeds: S)
    where
        S: Into<Vec<String>>,
    {
        *self.seed_list.write() = seeds.into();
    }

    /// Returns the configured seed list.
    pub fn seed_list(&self) -> Vec<String> {
        self.seed_list.read().clone()
    }

    /// Returns the TCP listening port set for this node.
    pub fn port(&self) -> u16 {
        *self.port.read()
    }

    /// Updates the TCP listening port.
    pub fn set_port(&self, port: u16) {
        *self.port.write() = port;
    }

    /// Associates the system context with this local node.
    pub fn set_system_context(&self, context: Arc<dyn P2PContext>) {
        *self.system_context.write() = Some(context);
    }

    /// Detaches the system context during shutdown, breaking the strong
    /// `P2PContext <-> LocalNode` ownership cycle.
    pub fn clear_system_context(&self) {
        *self.system_context.write() = None;
    }

    /// Returns the previously attached system context if available.
    pub fn system_context(&self) -> Option<Arc<dyn P2PContext>> {
        self.system_context.read().as_ref().cloned()
    }

    /// Provides a handle to the shared protocol settings.
    pub fn settings(&self) -> Arc<ProtocolSettings> {
        Arc::clone(&self.settings)
    }

    /// Returns the last applied channel configuration snapshot.
    pub fn config(&self) -> ChannelsConfig {
        self.config.read().clone()
    }

    /// Generates the version payload broadcast during handshake.
    pub fn version_payload(&self) -> VersionPayload {
        let mut capabilities = self.capabilities.read().clone();

        let context = self.system_context();
        let current_height = context.as_ref().map_or(0, |ctx| ctx.current_block_index());

        let mut has_full_node = false;
        for capability in &mut capabilities {
            if let NodeCapability::FullNode { start_height } = capability {
                *start_height = current_height;
                has_full_node = true;
            }
        }
        if !has_full_node {
            capabilities.push(NodeCapability::full_node(current_height));
        }

        if !capabilities
            .iter()
            .any(|cap| matches!(cap, NodeCapability::ArchivalNode))
        {
            capabilities.push(NodeCapability::archival_node());
        }

        VersionPayload::create(
            self.settings.network,
            self.nonce,
            self.user_agent.clone(),
            capabilities,
        )
    }

    /// Returns a list of network addresses used to respond to `GetAddr` messages.
    /// Groups entries by IP address (not socket address) and returns one entry per
    /// unique IP, using the version timestamp rather than the snapshot timestamp.
    pub fn address_book(&self) -> Vec<NetworkAddressWithTime> {
        let guard = self.remote_nodes.read();

        // Group by IP address, keeping the first entry seen per unique IP.
        let mut seen_ips: HashMap<IpAddr, &RemoteActorEntry> = HashMap::new();
        for entry in guard.values() {
            if entry.snapshot.listen_tcp_port == 0 {
                continue;
            }
            let ip = Self::normalize_ip_addr(entry.snapshot.remote_address.ip());
            seen_ips.entry(ip).or_insert(entry.as_ref());
        }

        let mut rng = thread_rng();
        seen_ips
            .values()
            .copied()
            .choose_multiple(&mut rng, MAX_COUNT_TO_SEND)
            .into_iter()
            .map(|entry| {
                let ip = Self::normalize_ip_addr(entry.snapshot.remote_address.ip());
                let mut capabilities = entry.version.capabilities.clone();

                let mut has_tcp = false;
                for capability in &mut capabilities {
                    if let NodeCapability::TcpServer { port } = capability {
                        *port = entry.snapshot.listen_tcp_port;
                        has_tcp = true;
                    }
                }

                if !has_tcp {
                    capabilities.push(NodeCapability::tcp_server(entry.snapshot.listen_tcp_port));
                }

                NetworkAddressWithTime::new(entry.version.timestamp, ip, capabilities)
            })
            .collect()
    }

    /// Applies channel configuration updates to the internal capability view.
    pub fn apply_channels_config(&self, config: &ChannelsConfig) {
        *self.config.write() = config.clone();

        let listener_port = config.tcp.map_or(0, |endpoint| endpoint.port());
        self.set_port(listener_port);

        let mut capabilities = self.capabilities.write();

        // Ensure TCP capability is aligned with configured port.
        if let Some(endpoint) = config.tcp {
            let mut updated = false;
            for capability in capabilities.iter_mut() {
                if let NodeCapability::TcpServer { port } = capability {
                    *port = endpoint.port();
                    updated = true;
                    break;
                }
            }
            if !updated {
                capabilities.push(NodeCapability::tcp_server(endpoint.port()));
            }
        } else {
            capabilities.retain(|cap| !matches!(cap, NodeCapability::TcpServer { .. }));
        }

        // Toggle compression capability.
        capabilities.retain(|cap| !matches!(cap, NodeCapability::DisableCompression));
        if !config.enable_compression {
            capabilities.push(NodeCapability::disable_compression());
        }
    }

    fn record_broadcast(&self, event: BroadcastEvent) {
        let limit = self.config.read().broadcast_history_limit;
        if limit == 0 {
            return;
        }

        let mut guard = self.broadcasts.write();
        guard.push_back(event);
        while guard.len() > limit {
            guard.pop_front();
        }
    }

    /// Determines whether a new remote connection should be accepted, mirroring
    /// the rules from the C# `LocalNode.AllowNewConnection` implementation.
    pub fn allow_new_connection(
        &self,
        snapshot: &RemoteNodeSnapshot,
        version: &VersionPayload,
    ) -> bool {
        self.allow_new_connection_with_trust(snapshot, version, false)
    }

    /// Determines whether a new remote connection should be accepted, bypassing
    /// the untrusted slot and per-IP caps when `is_trusted` is `true`.
    pub fn allow_new_connection_with_trust(
        &self,
        snapshot: &RemoteNodeSnapshot,
        version: &VersionPayload,
        is_trusted: bool,
    ) -> bool {
        if version.network != self.settings.network {
            return false;
        }

        // Check if this is our own nonce (self-connection)
        if version.nonce == self.nonce {
            return false;
        }

        let remote_ip = Self::normalize_ip(snapshot.remote_address);

        // A ban may have been issued after the TCP handshake, for faults found
        // later in the session; it applies to the next attempt as well.
        if self.is_ip_banned(&remote_ip) {
            return false;
        }

        if !is_trusted {
            let config = self.config();
            let peers = self.read_peers();
            // SECURITY: Accepted-but-unregistered (pre-Version) inbound connections
            // occupy slots too, so they must be counted against both caps.
            let pending_total = self.pending_inbound.read().len();

            if config.max_connections > 0 && peers.len() + pending_total >= config.max_connections {
                return false;
            }

            // SECURITY FIX (H-5): Use O(1) lookup instead of O(n) scan to prevent DoS
            // The previous implementation used filter().count() which was O(n) and could
            // be exploited by attackers to slow down connection acceptance.
            if config.max_connections_per_address > 0 {
                drop(peers); // Release peers lock before acquiring peers_by_ip lock
                let per_address = self
                    .peers_by_ip
                    .read()
                    .get(&remote_ip)
                    .map_or(0, std::collections::HashSet::len)
                    + self.pending_inbound_for_ip(remote_ip);

                if per_address >= config.max_connections_per_address {
                    return false;
                }
            } else {
                drop(peers);
            }
        }
        let nodes = self.read_remote_nodes();
        let duplicate = nodes.values().any(|entry| {
            let existing_ip = Self::normalize_ip(entry.snapshot.remote_address);
            existing_ip == remote_ip && entry.version.nonce == version.nonce
        });
        drop(nodes);

        !duplicate
    }

    fn normalize_ip(addr: SocketAddr) -> IpAddr {
        Self::normalize_ip_addr(addr.ip())
    }

    /// Collapses IPv4-mapped IPv6 addresses so one host cannot hold separate
    /// ban and reputation entries per address family.
    pub(super) fn normalize_ip_addr(ip: IpAddr) -> IpAddr {
        match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
            IpAddr::V4(_) => ip,
        }
    }

    /// Registers a remote node session and synchronises its snapshot with the peer registry.
    pub fn register_remote_node(
        &self,
        peer: PeerRef,
        snapshot: RemoteNodeSnapshot,
        version: VersionPayload,
    ) {
        self.register_remote_node_with_direction(peer, snapshot, version, false);
    }

    /// Registers a remote node session with explicit connection direction so
    /// inbound slot reservations cannot starve outbound connections.
    pub fn register_remote_node_with_direction(
        &self,
        peer: PeerRef,
        snapshot: RemoteNodeSnapshot,
        version: VersionPayload,
        inbound: bool,
    ) {
        let peer_id = peer.id();

        {
            let mut peers = self.write_peers();
            peers.insert(snapshot.remote_address, snapshot.clone());
        }

        let remote_ip = Self::normalize_ip(snapshot.remote_address);
        self.peers_by_ip
            .write()
            .entry(remote_ip)
            .or_default()
            .insert(snapshot.remote_address);

        self.clear_pending(&snapshot.remote_address);

        let remote_addr = snapshot.remote_address;
        let last_block_index = AtomicU32::new(snapshot.last_block_index);
        let last_activity_secs = AtomicU64::new(snapshot.timestamp);

        let mut nodes = self.write_remote_nodes();
        let prev = nodes.insert(
            peer_id,
            Arc::new(RemoteActorEntry {
                peer,
                snapshot,
                last_block_index,
                last_activity_secs,
                version,
                inbound,
            }),
        );
        drop(nodes);

        let mut peer_ids = self.remote_peer_ids.write();
        if let Some(old) = prev
            && old.snapshot.remote_address != remote_addr
            && peer_ids.get(&old.snapshot.remote_address) == Some(&peer_id)
        {
            peer_ids.remove(&old.snapshot.remote_address);
        }
        peer_ids.insert(remote_addr, peer_id);
    }

    /// Removes the remote node entry and associated peer snapshot.
    pub fn unregister_remote_node(&self, peer_id: PeerId) -> Option<RemoteNodeSnapshot> {
        let entry = {
            let mut nodes = self.write_remote_nodes();
            nodes.remove(&peer_id)
        };

        if let Some(entry) = entry {
            {
                let mut peer_ids = self.remote_peer_ids.write();
                if peer_ids.get(&entry.snapshot.remote_address) == Some(&peer_id) {
                    peer_ids.remove(&entry.snapshot.remote_address);
                }
            }
            self.remove_peer(&entry.snapshot.remote_address);
            self.clear_pending(&entry.snapshot.remote_address);
            Some(entry.live_snapshot())
        } else {
            None
        }
    }

    /// Returns handles for all registered remote node sessions.
    pub fn remote_peer_refs(&self) -> Vec<PeerRef> {
        self.read_remote_nodes()
            .values()
            .map(|entry| entry.peer.clone())
            .collect()
    }

    fn read_peers(&self) -> RwLockReadGuard<'_, HashMap<SocketAddr, RemoteNodeSnapshot>> {
        self.peers.read()
    }

    fn write_peers(&self) -> RwLockWriteGuard<'_, HashMap<SocketAddr, RemoteNodeSnapshot>> {
        self.peers.write()
    }

    fn read_remote_nodes(&self) -> RwLockReadGuard<'_, HashMap<PeerId, Arc<RemoteActorEntry>>> {
        self.remote_nodes.read()
    }

    fn write_remote_nodes(&self) -> RwLockWriteGuard<'_, HashMap<PeerId, Arc<RemoteActorEntry>>> {
        self.remote_nodes.write()
    }
}

impl Default for LocalNode {
    fn default() -> Self {
        Self::new(
            Arc::new(ProtocolSettings::default()),
            10333,
            "neo-rust".to_string(),
        )
    }
}
