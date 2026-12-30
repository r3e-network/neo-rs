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

#[derive(Debug, Default)]
pub(super) struct PeerRegistry {
    peers: HashMap<SocketAddr, RemoteNodeSnapshot>,
    peers_by_ip: HashMap<IpAddr, HashSet<SocketAddr>>,
    remote_nodes: HashMap<PeerId, Arc<RemoteActorEntry>>,
    remote_peer_ids: HashMap<SocketAddr, PeerId>,
}

impl PeerRegistry {
    fn add_peer(&mut self, snapshot: RemoteNodeSnapshot, timestamp: u64) {
        let addr = snapshot.remote_address;
        let last_block_index = snapshot.last_block_index;
        let ip = LocalNode::normalize_ip(addr);
        let is_new = !self.peers.contains_key(&addr);
        self.peers
            .entry(addr)
            .and_modify(|existing| existing.touch(last_block_index, timestamp))
            .or_insert(snapshot);
        if is_new {
            self.peers_by_ip.entry(ip).or_default().insert(addr);
        }
    }

    fn insert_peer(&mut self, snapshot: RemoteNodeSnapshot) {
        let addr = snapshot.remote_address;
        let ip = LocalNode::normalize_ip(addr);
        self.peers.insert(addr, snapshot);
        self.peers_by_ip.entry(ip).or_default().insert(addr);
    }

    fn remove_peer(&mut self, addr: &SocketAddr) -> bool {
        let removed = self.peers.remove(addr).is_some();
        if removed {
            let ip = LocalNode::normalize_ip(*addr);
            if let Some(addrs) = self.peers_by_ip.get_mut(&ip) {
                addrs.remove(addr);
                if addrs.is_empty() {
                    self.peers_by_ip.remove(&ip);
                }
            }
        }
        removed
    }

    fn reconcile_removed_addr(&mut self, removed_peer_id: PeerId, addr: SocketAddr) -> bool {
        let survivor = self
            .remote_nodes
            .iter()
            .filter(|(_, entry)| entry.snapshot.remote_address == addr)
            .max_by_key(|&(&id, _)| id)
            .map(|(&id, entry)| (id, entry.live_snapshot()));
        if self.remote_peer_ids.get(&addr) != Some(&removed_peer_id) {
            return false;
        }
        if let Some((surviving_id, surviving_snap)) = survivor {
            self.remote_peer_ids.insert(addr, surviving_id);
            self.insert_peer(surviving_snap);
            false
        } else {
            self.remote_peer_ids.remove(&addr);
            self.remove_peer(&addr);
            true
        }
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
    /// Synchronized peer snapshots, IP index, and live remote node sessions.
    pub(super) registry: RwLock<PeerRegistry>,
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
        self.registry.read().peers.len()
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
            registry: RwLock::new(PeerRegistry::default()),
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
        self.registry.read().peers.len()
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
        let snapshot = RemoteNodeSnapshot {
            remote_address,
            remote_port: remote_address.port(),
            listen_tcp_port,
            last_block_index,
            version,
            services,
            timestamp,
        };
        self.registry.write().add_peer(snapshot, timestamp);
    }

    /// Updates the last known block height for the specified peer.
    pub fn update_peer_height(&self, remote_address: &SocketAddr, last_block_index: u32) {
        let timestamp = unix_secs();
        {
            let registry = self.registry.read();
            if let Some(&peer_id) = registry.remote_peer_ids.get(remote_address)
                && let Some(entry) = registry.remote_nodes.get(&peer_id)
            {
                entry
                    .last_block_index
                    .fetch_max(last_block_index, Ordering::Relaxed);
                entry
                    .last_activity_secs
                    .fetch_max(timestamp, Ordering::Relaxed);
                return;
            }
        }
        let mut registry = self.registry.write();
        if let Some(&peer_id) = registry.remote_peer_ids.get(remote_address)
            && let Some(entry) = registry.remote_nodes.get(&peer_id)
        {
            entry
                .last_block_index
                .fetch_max(last_block_index, Ordering::Relaxed);
            entry
                .last_activity_secs
                .fetch_max(timestamp, Ordering::Relaxed);
            return;
        }
        if let Some(snapshot) = registry.peers.get_mut(remote_address) {
            snapshot.touch(last_block_index, timestamp);
        }
    }

    /// Removes a peer from the local registry.
    /// SECURITY: Also maintains the peers_by_ip index for O(1) connection-per-IP lookups.
    pub fn remove_peer(&self, address: &SocketAddr) -> bool {
        self.registry.write().remove_peer(address)
    }

    pub(super) fn remove_peer_if_unowned(&self, address: &SocketAddr) -> bool {
        let mut registry = self.registry.write();
        if registry.remote_peer_ids.contains_key(address) {
            return false;
        }
        registry.remove_peer(address)
    }

    pub(super) fn has_remote_peer(&self, address: &SocketAddr) -> bool {
        self.registry.read().remote_peer_ids.contains_key(address)
    }

    /// Returns the list of connected peer endpoints.
    pub fn get_peers(&self) -> Vec<SocketAddr> {
        self.registry.read().peers.keys().copied().collect()
    }

    /// Returns endpoints for currently connected outbound peer sessions only.
    pub fn outbound_peers(&self) -> Vec<SocketAddr> {
        self.registry
            .read()
            .remote_nodes
            .values()
            .filter(|entry| !entry.inbound)
            .map(|entry| entry.snapshot.remote_address)
            .collect()
    }

    /// Returns detailed snapshots of connected peers, mirroring the data exposed by C# RemoteNode.
    pub fn remote_nodes(&self) -> Vec<RemoteNodeSnapshot> {
        let registry = self.registry.read();
        let mut live_addrs = HashSet::with_capacity(registry.remote_nodes.len());
        let mut snapshots =
            Vec::with_capacity(registry.remote_nodes.len().max(registry.peers.len()));
        for entry in registry.remote_nodes.values() {
            live_addrs.insert(entry.snapshot.remote_address);
            snapshots.push(entry.live_snapshot());
        }
        for snapshot in registry.peers.values() {
            if !live_addrs.contains(&snapshot.remote_address) {
                snapshots.push(snapshot.clone());
            }
        }
        snapshots
    }

    pub(super) fn remote_entries(&self) -> Vec<Arc<RemoteActorEntry>> {
        self.registry
            .read()
            .remote_nodes
            .values()
            .cloned()
            .collect()
    }

    /// Returns snapshots for remote peers tracked by the local node.
    pub fn remote_snapshots(&self) -> Vec<RemoteNodeSnapshot> {
        self.registry
            .read()
            .remote_nodes
            .values()
            .map(|entry| entry.live_snapshot())
            .collect()
    }

    /// Returns the maximum reported block height across connected peers.
    pub fn max_peer_block_height(&self) -> u32 {
        self.registry
            .read()
            .remote_nodes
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
        let guard = self.registry.read();

        // Group by IP address, keeping the first entry seen per unique IP.
        let mut seen_ips: HashMap<IpAddr, &RemoteActorEntry> = HashMap::new();
        for entry in guard.remote_nodes.values() {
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
        self.allow_new_connection_for_peer(snapshot, version, is_trusted, None)
    }

    pub(super) fn allow_new_connection_for_peer(
        &self,
        snapshot: &RemoteNodeSnapshot,
        version: &VersionPayload,
        is_trusted: bool,
        reserved_slot_key: Option<&str>,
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

        let config = if is_trusted {
            None
        } else {
            Some(self.config())
        };
        let registry = self.registry.read();

        if let Some(config) = config {
            // SECURITY: Accepted-but-unregistered (pre-Version) inbound connections
            // occupy slots too, so they must be counted against both caps. Exclude
            // this peer's own reservation while it is still being promoted.
            let pending = self.pending_inbound.read();
            let self_reserved =
                usize::from(reserved_slot_key.is_some_and(|k| pending.contains_key(k)));
            let pending_total = pending.len().saturating_sub(self_reserved);

            if config.max_connections > 0
                && registry.peers.len() + pending_total >= config.max_connections
            {
                return false;
            }

            // SECURITY FIX (H-5): Use O(1) lookup instead of O(n) scan to prevent DoS
            // The previous implementation used filter().count() which was O(n) and could
            // be exploited by attackers to slow down connection acceptance.
            if config.max_connections_per_address > 0 {
                let pending_for_ip = pending
                    .iter()
                    .filter(|(key, addr)| {
                        reserved_slot_key != Some(key.as_str())
                            && Self::normalize_ip(**addr) == remote_ip
                    })
                    .count();
                let per_address = registry
                    .peers_by_ip
                    .get(&remote_ip)
                    .map_or(0, std::collections::HashSet::len)
                    + pending_for_ip;

                if per_address >= config.max_connections_per_address {
                    return false;
                }
            }
        }
        let duplicate = registry.remote_nodes.values().any(|entry| {
            let existing_ip = Self::normalize_ip(entry.snapshot.remote_address);
            existing_ip == remote_ip && entry.version.nonce == version.nonce
        });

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
        let slot_key = inbound.then(|| peer.label());
        let remote_addr = snapshot.remote_address;
        let last_block_index = AtomicU32::new(snapshot.last_block_index);
        let last_activity_secs = AtomicU64::new(snapshot.timestamp);

        let cleared_old_addr = {
            let mut registry = self.registry.write();
            if let Some(ref key) = slot_key {
                self.pending_inbound.write().remove(key);
            }
            registry.insert_peer(snapshot.clone());
            let prev = registry.remote_nodes.insert(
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
            registry.remote_peer_ids.insert(remote_addr, peer_id);
            if let Some(old) = prev
                && old.snapshot.remote_address != remote_addr
            {
                let old_addr = old.snapshot.remote_address;
                registry
                    .reconcile_removed_addr(peer_id, old_addr)
                    .then_some(old_addr)
            } else {
                None
            }
        };

        self.clear_pending(&remote_addr);
        if let Some(old_addr) = cleared_old_addr {
            self.clear_pending(&old_addr);
        }
    }

    /// Removes the remote node entry and associated peer snapshot.
    pub fn unregister_remote_node(&self, peer_id: PeerId) -> Option<RemoteNodeSnapshot> {
        let (entry, removed_addr) = {
            let mut registry = self.registry.write();
            let entry = registry.remote_nodes.remove(&peer_id)?;
            let addr = entry.snapshot.remote_address;
            let removed = registry.reconcile_removed_addr(peer_id, addr);
            (entry, removed.then_some(addr))
        };
        if let Some(addr) = removed_addr {
            self.clear_pending(&addr);
        }
        Some(entry.live_snapshot())
    }

    /// Returns handles for all registered remote node sessions.
    pub fn remote_peer_refs(&self) -> Vec<PeerRef> {
        self.registry
            .read()
            .remote_nodes
            .values()
            .map(|entry| entry.peer.clone())
            .collect()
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
