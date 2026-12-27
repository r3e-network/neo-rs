//! Core peer management primitives shared across the networking actors.
//!
//! This module mirrors the behaviour provided by the C# `Neo.Network.P2P.Peer`
//! base class.  The original implementation exposes a rich set of utilities for
//! tracking connected nodes, coordinating outbound connection attempts and
//! handling timer driven maintenance.  The Rust port below follows the same
//! design so higher level actors (such as `LocalNodeActor`) can delegate all
//! bookkeeping to this component while preserving actor-runtime semantics.

use super::{
    PeerId, PeerRef, channels_config::ChannelsConfig, local_node::RemoteNodeSnapshot,
    payloads::VersionPayload, validate_peer_endpoint,
};
use if_addrs::get_if_addrs;
use indexmap::IndexSet;
use rand::{Rng, seq::IteratorRandom, thread_rng};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tracing::{trace, warn};

/// Interval used for connection maintenance checks (matches the C# timer).
pub(crate) const PEER_TIMER_INTERVAL: Duration = Duration::from_millis(5_000);

/// Ensures that we always request enough peers from the seed list when the
/// connection pool is empty.  Mirrors C# `MaxCountFromSeedList`.
pub const MAX_COUNT_FROM_SEED_LIST: usize = 5;

/// Lightweight timer message delivered to peer actors.
#[derive(Debug, Clone, Copy, Default)]
pub struct PeerTimer;

/// Tracks per-peer connection metadata for currently connected nodes.
#[derive(Clone, Debug)]
pub struct ConnectedPeer {
    /// The remote node's typed session handle.
    pub peer: PeerRef,
    /// Local endpoint the connection uses.
    pub endpoint: SocketAddr,
    /// The peer's remote endpoint.
    pub remote_endpoint: SocketAddr,
    /// Whether the peer bypasses connection limits (seed/trusted).
    pub is_trusted: bool,
    /// Whether the connection was initiated by the remote peer.
    pub is_inbound: bool,
    /// When the connection was established.
    pub established_at: Instant,
}

/// Maximum number of unconnected peers kept from any single `/16` (IPv4) or `/48` (IPv6) subnet.
const MAX_UNCONNECTED_PER_SUBNET: usize = 16;

/// Neo v3.11.6 (`Peer.cs`, PR #4954): bounded per-endpoint retry & cooldown parameters.
pub(crate) const MAX_CONNECTION_RETRIES: u32 = 3;
pub(crate) const MAX_BACKOFF_ENTRIES: usize = 1_000;
pub(crate) const MAX_OVERFLOW_BACKOFF_ENTRIES: usize = 1_000;
pub(crate) const RETRY_BASE_DELAY: Duration = Duration::from_secs(15);
pub(crate) const RETRY_ENTRY_RETENTION: Duration = Duration::from_secs(5 * 60);
pub(crate) const DEFAULT_COOLDOWN_DURATION: Duration = Duration::from_secs(10 * 60);
pub(crate) const SEED_COOLDOWN_DURATION: Duration = Duration::from_secs(2 * 60);

#[derive(Debug, Clone, Copy)]
struct PeerRetryEntry {
    failures: u32,
    next_retry_at: Option<Instant>,
    expires_at: Instant,
}

/// Internal state mirroring the C# `Peer` fields.
pub struct PeerState {
    config: ChannelsConfig,
    listener_tcp_port: u16,
    connected_peers: HashMap<PeerId, ConnectedPeer>,
    connected_endpoint_index: HashMap<SocketAddr, usize>,
    connected_addresses: HashMap<IpAddr, usize>,
    inbound_peers_count: usize,
    unconnected_peers: IndexSet<SocketAddr>,
    unconnected_subnet_counts: HashMap<IpAddr, usize>,
    connecting_peers: HashSet<SocketAddr>,
    peer_backoff: HashMap<SocketAddr, PeerRetryEntry>,
    overflow_backoff: HashMap<SocketAddr, Instant>,
    seed_endpoints: HashSet<SocketAddr>,
    trusted_ip_addresses: HashSet<IpAddr>,
    local_addresses: HashSet<IpAddr>,
    timer_active: bool,
    upnp_configured: bool,
    configured: bool,
}

impl fmt::Debug for PeerState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerState")
            .field("listener_tcp_port", &self.listener_tcp_port)
            .field("connected_peers", &self.connected_peers.len())
            .field("unconnected_peers", &self.unconnected_peers.len())
            .field("connecting_peers", &self.connecting_peers.len())
            .field("trusted_ip_addresses", &self.trusted_ip_addresses.len())
            .field("local_addresses", &self.local_addresses)
            .field("timer_active", &self.timer_active)
            .field("upnp_configured", &self.upnp_configured)
            .finish()
    }
}

impl PeerState {
    /// Creates the peer state, seeding it with discovered local addresses so we
    /// can avoid self connections just like the C# implementation.
    pub fn new(initial_port: u16) -> Self {
        Self {
            config: ChannelsConfig::default(),
            listener_tcp_port: initial_port,
            connected_peers: HashMap::new(),
            connected_endpoint_index: HashMap::new(),
            connected_addresses: HashMap::new(),
            inbound_peers_count: 0,
            unconnected_peers: IndexSet::new(),
            unconnected_subnet_counts: HashMap::new(),
            connecting_peers: HashSet::new(),
            peer_backoff: HashMap::new(),
            overflow_backoff: HashMap::new(),
            seed_endpoints: HashSet::new(),
            trusted_ip_addresses: HashSet::new(),
            local_addresses: HashSet::new(),
            timer_active: false,
            upnp_configured: false,
            configured: false,
        }
    }

    /// Applies the runtime configuration and activates periodic maintenance
    /// exactly like `Peer.OnStart`.
    pub fn configure(&mut self, config: ChannelsConfig) {
        self.listener_tcp_port = config.tcp.map_or(0, |endpoint| endpoint.port());
        self.config = config;
        self.configured = true;
        self.timer_active = true;
    }

    /// Returns the active channel configuration.
    pub fn config(&self) -> &ChannelsConfig {
        &self.config
    }

    /// Returns whether `configure()` has been called at least once.
    pub fn is_configured(&self) -> bool {
        self.configured
    }

    /// Disables the periodic maintenance timer flag.
    pub fn cancel_timer(&mut self) {
        self.timer_active = false;
    }

    /// Inserts new peers into the unconnected pool, applying the same
    /// filtering rules as the C# implementation.
    /// SECURITY: Also validates peer endpoints to reject invalid addresses.
    pub fn add_unconnected_peers<I>(&mut self, endpoints: I)
    where
        I: IntoIterator<Item = SocketAddr>,
    {
        self.queue_unconnected_peers(endpoints, usize::MAX);
    }

    /// Restored anchors can skip the initial seed resolution. Remember the
    /// configured local ports for the normal seed cooldown in that case too.
    pub(crate) fn replenish_loopback_seeds(
        &mut self,
        seeds: impl IntoIterator<Item = SocketAddr>,
        limit: usize,
    ) {
        let seeds: Vec<_> = seeds
            .into_iter()
            .map(normalize_endpoint)
            .filter(|addr| addr.ip().is_loopback())
            .collect();
        if seeds.is_empty() {
            return;
        }
        // A full resolution can also contain other addresses (e.g. localhost).
        // Keep their cooldowns until the next full seed-list refresh.
        self.seed_endpoints.extend(seeds.iter().copied());
        self.queue_unconnected_peers(seeds, limit);
    }

    fn queue_unconnected_peers(
        &mut self,
        endpoints: impl IntoIterator<Item = SocketAddr>,
        mut remaining: usize,
    ) {
        let cap = self.unconnected_max();
        if cap == 0 || remaining == 0 {
            return;
        }
        self.ensure_local_addresses();
        self.prune_expired_backoff(Instant::now());
        let mut rng = thread_rng();

        for endpoint in endpoints {
            let endpoint = normalize_endpoint(endpoint);

            // SECURITY: Validate peer endpoint before adding
            if validate_peer_endpoint(&endpoint).is_err() {
                trace!(
                    target: "neo",
                    endpoint = %endpoint,
                    "rejecting unconnected peer: invalid endpoint"
                );
                continue;
            }

            if (endpoint.port() == self.listener_tcp_port
                && self.local_addresses.contains(&endpoint.ip()))
                || self.connected_endpoint_index.contains_key(&endpoint)
                || self.connecting_peers.contains(&endpoint)
                || self.peer_backoff.contains_key(&endpoint)
                || self.overflow_backoff.contains_key(&endpoint)
                || self.unconnected_peers.contains(&endpoint)
            {
                continue;
            }

            let is_loopback = normalize_ip_for_subnet(endpoint.ip()).is_loopback();
            let bucket = subnet_bucket(endpoint.ip());
            if !is_loopback
                && self
                    .unconnected_subnet_counts
                    .get(&bucket)
                    .copied()
                    .unwrap_or(0)
                    >= MAX_UNCONNECTED_PER_SUBNET
            {
                continue;
            }

            if self.unconnected_peers.len() >= cap {
                let idx = rng.gen_range(0..self.unconnected_peers.len());
                let Some(evicted) = self.unconnected_peers.swap_remove_index(idx) else {
                    break;
                };
                self.decrement_unconnected_subnet(&evicted);
            }

            // Only eligible new endpoints consume the requested batch.
            if self.unconnected_peers.insert(endpoint) {
                if !is_loopback {
                    *self.unconnected_subnet_counts.entry(bucket).or_insert(0) += 1;
                }
                remaining -= 1;
                if remaining == 0 {
                    break;
                }
            }
        }
    }

    fn decrement_unconnected_subnet(&mut self, endpoint: &SocketAddr) {
        if !normalize_ip_for_subnet(endpoint.ip()).is_loopback() {
            let bucket = subnet_bucket(endpoint.ip());
            if let Some(count) = self.unconnected_subnet_counts.get_mut(&bucket) {
                if *count > 1 {
                    *count -= 1;
                } else {
                    self.unconnected_subnet_counts.remove(&bucket);
                }
            }
        }
    }

    fn remove_unconnected_entry(&mut self, endpoint: &SocketAddr) {
        if self.unconnected_peers.swap_remove(endpoint) {
            self.decrement_unconnected_subnet(endpoint);
        }
    }

    fn add_connected_endpoint(&mut self, endpoint: SocketAddr) {
        *self.connected_endpoint_index.entry(endpoint).or_insert(0) += 1;
    }

    fn remove_connected_endpoint(&mut self, endpoint: &SocketAddr) {
        if let Some(count) = self.connected_endpoint_index.get_mut(endpoint) {
            if *count > 1 {
                *count -= 1;
            } else {
                self.connected_endpoint_index.remove(endpoint);
            }
        }
    }

    /// Marks the specified endpoint as being in the connecting state.  Returns
    /// `true` if the connection attempt should proceed.
    /// SECURITY: Validates peer endpoints before allowing connections.
    pub fn begin_connect(&mut self, endpoint: SocketAddr, is_trusted: bool) -> bool {
        let endpoint = normalize_endpoint(endpoint);

        // SECURITY: Validate peer endpoint
        if validate_peer_endpoint(&endpoint).is_err() {
            trace!(
                target: "neo",
                endpoint = %endpoint,
                "rejecting connection: invalid endpoint"
            );
            return false;
        }

        self.ensure_local_addresses();
        if endpoint.port() == self.listener_tcp_port
            && self.local_addresses.contains(&endpoint.ip())
        {
            return false;
        }

        if !is_trusted
            && self.config.max_connections > 0
            && self.connected_peers.len() >= self.config.max_connections
        {
            return false;
        }

        let count = self
            .connected_addresses
            .get(&endpoint.ip())
            .copied()
            .unwrap_or_default();
        if !is_trusted
            && self.config.max_connections_per_address > 0
            && count >= self.config.max_connections_per_address
        {
            return false;
        }

        if self.subnet_cap_reached(endpoint.ip(), is_trusted) {
            trace!(
                target: "neo",
                endpoint = %endpoint,
                "rejecting connection: anti-eclipse subnet cap reached"
            );
            return false;
        }

        if self.connected_endpoint_index.contains_key(&endpoint) {
            return false;
        }

        if !is_trusted && self.connecting_capacity() == 0 {
            return false;
        }

        if !self.connecting_peers.insert(endpoint) {
            return false;
        }

        if is_trusted {
            self.trusted_ip_addresses.insert(endpoint.ip());
        }

        true
    }

    /// Clears the connecting flag when an outbound attempt fails and records the
    /// endpoint in the bounded retry/cooldown table (`Peer.OnTcpCommandFailed`, PR #4954).
    pub fn connection_failed(&mut self, endpoint: SocketAddr) {
        self.record_connection_failure_at(endpoint, Instant::now());
    }

    /// Registers known seed endpoints so they receive the shorter 2-minute cooldown.
    pub fn set_seed_endpoints<I>(&mut self, endpoints: I)
    where
        I: IntoIterator<Item = SocketAddr>,
    {
        self.seed_endpoints.clear();
        for endpoint in endpoints {
            self.seed_endpoints.insert(normalize_endpoint(endpoint));
        }
    }

    fn cooldown_duration(&self, endpoint: &SocketAddr) -> Duration {
        if self.seed_endpoints.contains(endpoint) {
            SEED_COOLDOWN_DURATION
        } else {
            DEFAULT_COOLDOWN_DURATION
        }
    }

    /// Records a connection failure for `endpoint` at `now`, scheduling exponential
    /// backoff retries (`15s`, `30s`, `60s`) followed by cooldown suppression.
    pub(crate) fn record_connection_failure_at(&mut self, endpoint: SocketAddr, now: Instant) {
        let endpoint = normalize_endpoint(endpoint);
        self.connecting_peers.remove(&endpoint);
        self.remove_unconnected_entry(&endpoint);
        self.prune_expired_backoff(now);

        let failures = self
            .peer_backoff
            .get(&endpoint)
            .map_or(1, |e| (e.failures + 1).min(MAX_CONNECTION_RETRIES + 1));

        let entry = if failures <= MAX_CONNECTION_RETRIES {
            let shift = failures - 1;
            let delay =
                Duration::from_secs(RETRY_BASE_DELAY.as_secs().saturating_mul(1u64 << shift));
            let next_retry_at = now + delay;
            PeerRetryEntry {
                failures,
                next_retry_at: Some(next_retry_at),
                expires_at: next_retry_at + RETRY_ENTRY_RETENTION,
            }
        } else {
            PeerRetryEntry {
                failures,
                next_retry_at: None,
                expires_at: now + self.cooldown_duration(&endpoint),
            }
        };

        if !self.peer_backoff.contains_key(&endpoint)
            && self.peer_backoff.len() >= MAX_BACKOFF_ENTRIES
            && !self.evict_earlier_expiring_backoff(entry.expires_at, now)
        {
            self.record_overflow_backoff(endpoint, now + RETRY_BASE_DELAY);
            return;
        }

        self.overflow_backoff.remove(&endpoint);
        self.peer_backoff.insert(endpoint, entry);
    }

    fn record_overflow_backoff(&mut self, endpoint: SocketAddr, expires_at: Instant) {
        if !self.overflow_backoff.contains_key(&endpoint)
            && self.overflow_backoff.len() >= MAX_OVERFLOW_BACKOFF_ENTRIES
            && let Some(victim) = self
                .overflow_backoff
                .iter()
                .min_by_key(|(_, exp)| *exp)
                .map(|(addr, _)| *addr)
        {
            self.overflow_backoff.remove(&victim);
        }
        self.overflow_backoff.insert(endpoint, expires_at);
    }

    fn prune_expired_backoff(&mut self, now: Instant) {
        self.peer_backoff.retain(|_, entry| now < entry.expires_at);
        self.overflow_backoff
            .retain(|_, expires_at| now < *expires_at);
    }

    fn evict_earlier_expiring_backoff(&mut self, candidate_expiry: Instant, now: Instant) -> bool {
        let Some((victim, victim_entry)) = self
            .peer_backoff
            .iter()
            .min_by_key(|(_, entry)| entry.expires_at)
            .map(|(addr, entry)| (*addr, *entry))
        else {
            return false;
        };
        if candidate_expiry <= victim_entry.expires_at {
            return false;
        }
        self.peer_backoff.remove(&victim);
        let suppress_until = victim_entry
            .next_retry_at
            .unwrap_or(victim_entry.expires_at);
        if suppress_until > now {
            self.record_overflow_backoff(victim, suppress_until);
        }
        true
    }

    /// Collects up to `limit` backed-off endpoints whose retry deadline has elapsed,
    /// ordered oldest-due first (`Peer.CollectDueRetryPeers`, PR #4954).
    pub fn collect_due_retry_peers(&mut self, limit: usize) -> Vec<SocketAddr> {
        self.collect_due_retry_peers_at(limit, Instant::now())
    }

    pub(crate) fn collect_due_retry_peers_at(
        &mut self,
        limit: usize,
        now: Instant,
    ) -> Vec<SocketAddr> {
        self.prune_expired_backoff(now);
        if limit == 0 || self.peer_backoff.is_empty() {
            return Vec::new();
        }

        let mut due: Vec<(SocketAddr, Instant)> = Vec::new();
        let mut already_connected: Vec<SocketAddr> = Vec::new();

        for (&endpoint, entry) in &self.peer_backoff {
            if self.connected_endpoint_index.contains_key(&endpoint) {
                already_connected.push(endpoint);
                continue;
            }
            let Some(retry_at) = entry.next_retry_at else {
                continue;
            };
            if retry_at > now || self.connecting_peers.contains(&endpoint) {
                continue;
            }
            if self.config.max_connections_per_address > 0
                && self
                    .connected_addresses
                    .get(&endpoint.ip())
                    .copied()
                    .unwrap_or_default()
                    >= self.config.max_connections_per_address
            {
                continue;
            }
            due.push((endpoint, retry_at));
        }

        for endpoint in already_connected {
            self.peer_backoff.remove(&endpoint);
        }

        due.sort_by_key(|(_, retry_at)| *retry_at);
        due.into_iter().take(limit).map(|(ep, _)| ep).collect()
    }

    /// Registers a successful connection and updates per-address counters.  The
    /// caller is responsible for ensuring the connection has been authorised.
    /// SECURITY: Validates peer endpoints before registering.
    pub fn register_connection(
        &mut self,
        peer: PeerRef,
        snapshot: &RemoteNodeSnapshot,
        is_trusted: bool,
        inbound: bool,
    ) -> bool {
        let remote_endpoint = normalize_endpoint(snapshot.remote_address);

        // SECURITY: Validate peer endpoint
        if validate_peer_endpoint(&remote_endpoint).is_err() {
            trace!(
                target: "neo",
                endpoint = %remote_endpoint,
                "rejecting registered connection: invalid endpoint"
            );
            return false;
        }

        self.connecting_peers.remove(&remote_endpoint);
        self.peer_backoff.remove(&remote_endpoint);
        self.overflow_backoff.remove(&remote_endpoint);

        if !is_trusted && self.config.max_connections > 0 {
            if self.connected_peers.len() >= self.config.max_connections {
                warn!(
                    target: "neo", endpoint = %remote_endpoint,
                    "connection limit reached while registering peer"
                );
                return false;
            }
            if inbound && self.inbound_peers_count >= self.config.max_inbound_connections() {
                warn!(
                    target: "neo",
                    endpoint = %remote_endpoint,
                    inbound = self.inbound_peers_count,
                    max_inbound = self.config.max_inbound_connections(),
                    "inbound connection limit reached; reserving slots for outbound peers"
                );
                return false;
            }
        }

        let ip_count = self
            .connected_addresses
            .get(&remote_endpoint.ip())
            .copied()
            .unwrap_or_default();
        if !is_trusted
            && self.config.max_connections_per_address > 0
            && ip_count >= self.config.max_connections_per_address
        {
            warn!(
                target: "neo",
                endpoint = %remote_endpoint,
                "connection limit per address reached while registering peer"
            );
            return false;
        }

        if let Some(existing) = self
            .connected_peers
            .values()
            .find(|peer| {
                peer.remote_endpoint == remote_endpoint
                    || peer.endpoint == remote_endpoint
                    || (snapshot.listen_tcp_port != 0
                        && peer.endpoint.ip() == remote_endpoint.ip()
                        && (peer.endpoint.port() == snapshot.listen_tcp_port
                            || peer.remote_endpoint.port() == snapshot.listen_tcp_port))
            })
            .cloned()
        {
            trace!(
                target: "neo",
                endpoint = %remote_endpoint,
                existing = %existing.peer.id(),
                "duplicate peer connection ignored"
            );
            return false;
        }

        if self.subnet_cap_reached(remote_endpoint.ip(), is_trusted) {
            trace!(
                target: "neo",
                endpoint = %remote_endpoint,
                "rejecting registered inbound connection: anti-eclipse subnet cap reached"
            );
            return false;
        }

        let count = self
            .connected_addresses
            .entry(remote_endpoint.ip())
            .or_insert(0);
        *count += 1;

        if is_trusted {
            self.trusted_ip_addresses.insert(remote_endpoint.ip());
        }

        let peer_id = peer.id();
        let advertised_endpoint = if snapshot.listen_tcp_port != 0
            && snapshot.listen_tcp_port != remote_endpoint.port()
        {
            SocketAddr::new(remote_endpoint.ip(), snapshot.listen_tcp_port)
        } else {
            remote_endpoint
        };
        self.add_connected_endpoint(advertised_endpoint);
        self.add_connected_endpoint(remote_endpoint);
        self.connected_peers.insert(
            peer_id,
            ConnectedPeer {
                peer,
                endpoint: advertised_endpoint,
                remote_endpoint,
                is_trusted,
                is_inbound: inbound,
                established_at: Instant::now(),
            },
        );
        if inbound {
            self.inbound_peers_count += 1;
        }
        true
    }

    /// Removes bookkeeping for the specified peer and returns the associated
    /// endpoints if it was tracked.
    pub fn unregister_connection(&mut self, peer_id: PeerId) -> Option<(SocketAddr, SocketAddr)> {
        if let Some(peer) = self.connected_peers.remove(&peer_id) {
            self.remove_connected_endpoint(&peer.endpoint);
            self.remove_connected_endpoint(&peer.remote_endpoint);
            if peer.is_inbound {
                self.inbound_peers_count = self.inbound_peers_count.saturating_sub(1);
            }
            let ip = peer.remote_endpoint.ip();
            if let Some(count) = self.connected_addresses.get_mut(&ip) {
                if *count > 1 {
                    *count -= 1;
                } else {
                    self.connected_addresses.remove(&ip);
                }
            }
            return Some((peer.endpoint, peer.remote_endpoint));
        }
        None
    }

    /// Number of active inbound connections.
    pub fn inbound_count(&self) -> usize {
        self.inbound_peers_count
    }

    /// Number of active connections.
    pub fn connected_count(&self) -> usize {
        self.connected_peers.len()
    }

    /// Returns a list with all currently tracked remote endpoints.
    pub fn connected_endpoints(&self) -> Vec<SocketAddr> {
        self.connected_peers
            .values()
            .map(|peer| peer.endpoint)
            .collect()
    }

    /// Returns the queued unconnected peers.
    pub fn unconnected_peers(&self) -> Vec<SocketAddr> {
        self.unconnected_peers.iter().copied().collect()
    }

    /// Number of known unconnected peers queued for dialing.
    pub fn unconnected_count(&self) -> usize {
        self.unconnected_peers.len()
    }

    /// Provides a snapshot of endpoints currently under connection attempts.
    pub fn connecting_endpoints(&self) -> Vec<SocketAddr> {
        self.connecting_peers.iter().copied().collect()
    }

    /// Determines how many additional connections are required to reach the
    /// configured minimum.
    pub fn connection_deficit(&self) -> usize {
        self.config
            .min_desired_connections
            .saturating_sub(self.connected_peers.len())
    }

    /// Selects a random subset of unconnected peers to attempt connecting to.
    pub fn take_connect_targets(&mut self, limit: usize) -> Vec<SocketAddr> {
        if limit == 0 || self.unconnected_peers.is_empty() {
            return Vec::new();
        }

        let mut rng = thread_rng();
        let selection: Vec<_> = self
            .unconnected_peers
            .iter()
            .copied()
            .choose_multiple(&mut rng, limit.min(self.unconnected_peers.len()));

        for endpoint in &selection {
            self.remove_unconnected_entry(endpoint);
        }

        selection
    }

    /// Indicates whether there are any queued unconnected peers.
    pub fn has_unconnected_peers(&self) -> bool {
        !self.unconnected_peers.is_empty()
    }

    fn unconnected_max(&self) -> usize {
        1_000
    }

    /// Returns how many concurrent connection attempts are allowed:
    /// 4× the desired minimum, capped at `max_connections` when set.
    pub fn connecting_capacity(&self) -> usize {
        let mut allowed = self.config.min_desired_connections * 4;
        if self.config.max_connections > 0 && allowed > self.config.max_connections {
            allowed = self.config.max_connections;
        }
        allowed.saturating_sub(self.connected_peers.len() + self.connecting_peers.len())
    }

    /// Claims the one-shot UPnP setup of C# `Peer.OnStart`; returns the listener
    /// port when this node should try UPnP, marking it as configured.
    #[cfg(feature = "upnp")]
    pub(crate) fn claim_upnp_setup(&mut self) -> Option<u16> {
        if self.listener_tcp_port == 0 || self.upnp_configured {
            return None;
        }
        self.ensure_local_addresses();
        if !upnp_eligible(&self.local_addresses) {
            return None;
        }
        self.upnp_configured = true;
        Some(self.listener_tcp_port)
    }

    /// Populates the local-address set on first use.
    ///
    /// Interface enumeration costs milliseconds on Windows, so it is deferred
    /// until a connection check actually needs the set. A set provided by the
    /// caller (e.g. from UPnP discovery in tests) is left untouched.
    fn ensure_local_addresses(&mut self) {
        if self.local_addresses.is_empty() {
            self.local_addresses = local_addresses_snapshot().clone();
        }
    }

    /// Records an address of this node learned after start-up (UPnP external IP).
    #[cfg(feature = "upnp")]
    pub(crate) fn add_local_address(&mut self, addr: IpAddr) {
        self.local_addresses.insert(addr.to_canonical());
    }
}

/// Messages handled by the peer controller.  These align with the public
/// commands exchanged with the C# actor hierarchy.
#[derive(Debug)]
pub enum PeerCommand {
    /// Applies the runtime configuration and starts the listener (equivalent to
    /// sending `ChannelsConfig` in C#).
    Configure {
        /// Channel/timeout configuration to install.
        config: ChannelsConfig,
        /// Optional pre-bound TCP listener created synchronously by the caller
        /// so bind errors (`EADDRINUSE`, `EACCES`) fail fast instead of dying
        /// inside the background actor loop.
        prebound_listener: Option<std::net::TcpListener>,
    },
    /// Adds more endpoints to the unconnected pool.
    AddPeers {
        /// Endpoints to remember for later connection attempts.
        endpoints: Vec<SocketAddr>,
    },
    /// Attempts to connect to the supplied endpoint.
    Connect {
        /// The endpoint to dial.
        endpoint: SocketAddr,
        /// Whether the endpoint bypasses connection limits.
        is_trusted: bool,
    },
    /// Registers a fully established remote node.
    ConnectionEstablished {
        /// The remote node's session handle.
        peer: PeerRef,
        /// Snapshot of the remote node's handshake state.
        snapshot: RemoteNodeSnapshot,
        /// Whether the peer bypasses connection limits.
        is_trusted: bool,
        /// Whether the connection was initiated by the peer.
        inbound: bool,
        /// The peer's advertised version.
        version: VersionPayload,
        /// Receives whether the connection was accepted.
        reply: oneshot::Sender<bool>,
    },
    /// Removes the connecting flag after a failure.
    ConnectionFailed {
        /// The endpoint whose attempt failed.
        endpoint: SocketAddr,
    },
    /// Handles termination of a remote session task.
    ConnectionTerminated {
        /// The identifier of the terminated session.
        peer_id: PeerId,
    },
    /// Returns the endpoints currently queued for connection.
    QueryConnectingPeers {
        /// Receives the currently connecting endpoints.
        reply: oneshot::Sender<Vec<SocketAddr>>,
    },
}

/// Process-wide local interface snapshot.
///
/// Mirrors C# `LocalNode.LocalAddresses`, which enumerates the host interfaces
/// once per process. Enumerating them is a system call that costs milliseconds
/// on Windows, so every `PeerState` shares the same snapshot instead of
/// repeating it per `NeoSystem` instance.
fn local_addresses_snapshot() -> &'static HashSet<IpAddr> {
    static LOCAL_ADDRESSES: OnceLock<HashSet<IpAddr>> = OnceLock::new();
    LOCAL_ADDRESSES.get_or_init(|| {
        let mut addresses = HashSet::new();
        match get_if_addrs() {
            Ok(iter) => {
                for iface in iter {
                    addresses.insert(iface.ip());
                }
            }
            Err(err) => {
                warn!(target: "neo", error = %err, "failed to enumerate local interfaces");
            }
        }
        addresses
    })
}

fn normalize_endpoint(endpoint: SocketAddr) -> SocketAddr {
    match endpoint {
        SocketAddr::V6(v6) => v6.ip().to_ipv4_mapped().map_or(SocketAddr::V6(v6), |ipv4| {
            SocketAddr::new(IpAddr::V4(ipv4), v6.port())
        }),
        _ => endpoint,
    }
}

// `is_intranet_address` unmaps IPv4-mapped addresses internally; `upnp_eligible`
// distinguishes IPv4 (mapped or native) from global IPv6 addresses.
#[cfg(any(test, feature = "upnp"))]
fn is_ipv4_mapped(addr: &IpAddr) -> bool {
    matches!(addr, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some())
}

/// C# `LocalAddresses.All(p => !p.IsIPv4MappedToIPv6 || IsIntranetAddress(p))`.
/// C# keeps every local address mapped to IPv6, so "IPv4-mapped" means IPv4;
/// Rust keeps IPv4 unmapped, so both forms count as IPv4 here.
#[cfg(any(test, feature = "upnp"))]
fn upnp_eligible(local_addresses: &HashSet<IpAddr>) -> bool {
    local_addresses.iter().all(|addr| {
        let is_v4 = matches!(addr, IpAddr::V4(_)) || is_ipv4_mapped(addr);
        !is_v4 || is_intranet_address(addr)
    })
}

/// C# v3.11.2 `Peer.IsIntranetAddress` (minus the caller-side local-address
/// set): the loopback block, the unspecified address, IPv4-mapped intranet
/// ranges, IPv6 link/site-local and fc00::/7 unique-local, plus the private
/// and reserved IPv4 ranges below. Peers learned through `Addr` must not
/// direct outbound connections into our network.
pub(crate) fn is_intranet_address(addr: &IpAddr) -> bool {
    // `UnMap`: IPv4-mapped IPv6 addresses are judged as IPv4.
    let addr = match addr {
        IpAddr::V6(v6) if let Some(v4) = v6.to_ipv4_mapped() => IpAddr::V4(v4),
        _ => *addr,
    };
    match addr {
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unicast_link_local()
                || (v6.segments()[0] & 0xffc0) == 0xfec0 // fec0::/10 site-local
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // fc00::/7 unique-local
        }
        IpAddr::V4(v4) => {
            let value = u32::from_be_bytes(v4.octets());
            (value & 0xff00_0000) == 0x0000_0000 // 0.0.0.0/8
                || (value & 0xff00_0000) == 0x0a00_0000 // 10/8
                || (value & 0xffc0_0000) == 0x6440_0000 // 100.64/10 CGNAT
                || (value & 0xff00_0000) == 0x7f00_0000 // 127/8
                || (value & 0xffff_0000) == 0xa9fe_0000 // 169.254/16 link-local
                || (value & 0xfff0_0000) == 0xac10_0000 // 172.16/12
                || (value & 0xffff_0000) == 0xc0a8_0000 // 192.168/16
        }
    }
}

fn normalize_ip_for_subnet(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

/// Maps an IP address to its anti-eclipse subnet bucket (`/16` for IPv4, `/48` for IPv6).
fn subnet_bucket(ip: IpAddr) -> IpAddr {
    match normalize_ip_for_subnet(ip) {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            IpAddr::V4(std::net::Ipv4Addr::new(a, b, 0, 0))
        }
        IpAddr::V6(v6) => {
            let [s0, s1, s2, ..] = v6.segments();
            IpAddr::V6(std::net::Ipv6Addr::new(s0, s1, s2, 0, 0, 0, 0, 0))
        }
    }
}

impl PeerState {
    fn subnet_cap_reached(&self, raw_ip: IpAddr, is_trusted: bool) -> bool {
        if is_trusted || self.config.max_connections_per_subnet == 0 {
            return false;
        }
        let target_ip = normalize_ip_for_subnet(raw_ip);
        if target_ip.is_loopback() {
            return false;
        }
        let bucket = subnet_bucket(target_ip);
        let subnet_count: usize = self
            .connected_addresses
            .iter()
            .filter(|(ip, _)| subnet_bucket(normalize_ip_for_subnet(**ip)) == bucket)
            .map(|(_, c)| *c)
            .sum();
        subnet_count >= self.config.max_connections_per_subnet
    }
}

impl Drop for PeerState {
    fn drop(&mut self) {
        self.timer_active = false;
    }
}

#[cfg(test)]
mod upnp_tests {
    use super::*;

    #[test]
    fn upnp_eligibility_matches_csharp_ipv4_mapped_semantics() {
        let intranet_and_global_v6: HashSet<IpAddr> = [
            "127.0.0.1".parse().unwrap(),
            "192.168.1.5".parse().unwrap(),
            "10.0.0.2".parse().unwrap(),
            "fe80::1".parse().unwrap(),
            "2001:db8::1".parse().unwrap(),
        ]
        .into_iter()
        .collect();
        assert!(upnp_eligible(&intranet_and_global_v6));

        let mapped_intranet: HashSet<IpAddr> = ["::ffff:10.0.0.1".parse().unwrap()].into();
        assert!(upnp_eligible(&mapped_intranet));

        assert!(upnp_eligible(&HashSet::new()));

        let with_public_v4: HashSet<IpAddr> =
            ["192.168.1.5".parse().unwrap(), "8.8.8.8".parse().unwrap()]
                .into_iter()
                .collect();
        assert!(!upnp_eligible(&with_public_v4));

        let mapped_public_v4: HashSet<IpAddr> = ["::ffff:8.8.8.8".parse().unwrap()].into();
        assert!(!upnp_eligible(&mapped_public_v4));
    }

    #[test]
    fn replenishing_local_seeds_preserves_resolved_seed_cooldowns() {
        let mut peer = PeerState::new(10333);
        let resolved = "127.0.0.1:10334".parse().unwrap();
        let literal = "127.0.0.1:10335".parse().unwrap();
        peer.set_seed_endpoints([resolved]);
        peer.replenish_loopback_seeds([literal], 1);
        assert_eq!(peer.cooldown_duration(&resolved), SEED_COOLDOWN_DURATION);
        assert_eq!(peer.cooldown_duration(&literal), SEED_COOLDOWN_DURATION);
        let other = "127.0.0.1:10336".parse().unwrap();
        assert_eq!(peer.cooldown_duration(&other), DEFAULT_COOLDOWN_DURATION);
    }

    #[test]
    fn anti_eclipse_subnet_bucketing_caps_v4_16_and_v6_48() {
        let mut peer = PeerState::new(10333);
        peer.config.max_connections = 40;
        peer.config.max_connections_per_address = 3;
        peer.config.max_connections_per_subnet = 2;

        // Two distinct IPs in 203.0.0.0/16 fill the subnet bucket; 3rd IP (including IPv4-mapped) is blocked.
        let ip1: IpAddr = "203.0.1.10".parse().unwrap();
        let ip2: IpAddr = "203.0.2.20".parse().unwrap();
        let ep3: SocketAddr = "203.0.3.30:10333".parse().unwrap();
        let ep3_mapped: SocketAddr = "[::ffff:203.0.4.40]:10333".parse().unwrap();
        let other_subnet: SocketAddr = "198.51.1.1:10333".parse().unwrap();

        assert!(peer.begin_connect(SocketAddr::new(ip1, 10333), false));
        peer.connected_addresses.insert(ip1, 1);
        assert!(peer.begin_connect(SocketAddr::new(ip2, 10333), false));
        peer.connected_addresses.insert(ip2, 1);
        assert!(!peer.begin_connect(ep3, false));
        assert!(!peer.begin_connect(ep3_mapped, false));
        assert!(peer.begin_connect(ep3, true));
        assert!(peer.begin_connect(other_subnet, false));

        // Same /48 IPv6 prefix shares one bucket; distinct /48 is allowed.
        assert_eq!(
            subnet_bucket("2001:db8:abcd:1::1".parse().unwrap()),
            subnet_bucket("2001:db8:abcd:ffff::9".parse().unwrap())
        );
        assert_ne!(
            subnet_bucket("2001:db8:abcd::1".parse().unwrap()),
            subnet_bucket("2001:db8:abce::1".parse().unwrap())
        );
    }

    #[cfg(feature = "upnp")]
    #[test]
    fn claim_upnp_setup_is_one_shot_and_skips_public_hosts() {
        let mut state = PeerState::new(10333);
        state.listener_tcp_port = 10333;
        state.local_addresses = ["127.0.0.1".parse().unwrap(), "192.168.1.5".parse().unwrap()]
            .into_iter()
            .collect();
        assert_eq!(state.claim_upnp_setup(), Some(10333));
        assert_eq!(state.claim_upnp_setup(), None);

        let mut public_state = PeerState::new(10333);
        public_state.listener_tcp_port = 10333;
        public_state.local_addresses = ["8.8.8.8".parse().unwrap()].into_iter().collect();
        assert_eq!(public_state.claim_upnp_setup(), None);

        let mut no_listener = PeerState::new(0);
        no_listener.listener_tcp_port = 0;
        no_listener.local_addresses = ["127.0.0.1".parse().unwrap()].into_iter().collect();
        assert_eq!(no_listener.claim_upnp_setup(), None);
    }

    #[test]
    fn register_connection_enforces_per_address_cap_for_inbound_multi_port() {
        let mut peer_state = PeerState::new(10333);
        peer_state.config.max_connections = 10;
        peer_state.config.min_desired_connections = 2;
        peer_state.config.max_connections_per_address = 1;
        peer_state.config.max_connections_per_subnet = 10;

        let make_peer = |id: u64, addr: &str, listen_port: u16| {
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            let (rtx, _rrx) = tokio::sync::mpsc::channel(1);
            let pref = PeerRef::new(PeerId(id), tx, rtx);
            let remote_address: SocketAddr = addr.parse().unwrap();
            let snap = RemoteNodeSnapshot {
                remote_address,
                remote_port: remote_address.port(),
                listen_tcp_port: listen_port,
                last_block_index: 0,
                version: 0,
                services: 0,
                timestamp: 0,
            };
            (pref, snap)
        };

        let (p1, s1) = make_peer(1, "203.0.113.10:40001", 0);
        let (p2, s2) = make_peer(2, "203.0.113.10:40002", 0);
        let (p3, s3) = make_peer(3, "203.0.113.10:40003", 0);

        assert!(peer_state.register_connection(p1, &s1, false, true));
        assert!(
            !peer_state.register_connection(p2, &s2, false, true),
            "second inbound connection from same IP on different port must be rejected"
        );
        assert!(peer_state.register_connection(p3, &s3, true, true));
    }

    #[test]
    fn outbound_connection_succeeds_when_inbound_slots_are_full() {
        let mut peer_state = PeerState::new(10333);
        peer_state.config.max_connections = 4;
        peer_state.config.min_desired_connections = 2;
        peer_state.config.max_connections_per_address = 3;
        peer_state.config.max_connections_per_subnet = 10;

        let make_peer = |id: u64, addr: &str| {
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            let (rtx, _rrx) = tokio::sync::mpsc::channel(1);
            let pref = PeerRef::new(PeerId(id), tx, rtx);
            let remote_address: SocketAddr = addr.parse().unwrap();
            let snap = RemoteNodeSnapshot {
                remote_address,
                remote_port: remote_address.port(),
                listen_tcp_port: 10333,
                last_block_index: 0,
                version: 0,
                services: 0,
                timestamp: 0,
            };
            (pref, snap)
        };

        let (in1, s1) = make_peer(1, "198.51.100.1:10333");
        let (in2, s2) = make_peer(2, "198.51.100.2:10333");
        let (in3, s3) = make_peer(3, "198.51.100.3:10333");
        let (out1, so1) = make_peer(4, "203.0.113.1:10333");
        let (out2, so2) = make_peer(5, "203.0.113.2:10333");

        assert_eq!(peer_state.config.max_inbound_connections(), 2);
        assert!(peer_state.register_connection(in1, &s1, false, true));
        assert!(peer_state.register_connection(in2, &s2, false, true));
        assert_eq!(peer_state.inbound_count(), 2);
        assert!(
            !peer_state.register_connection(in3, &s3, false, true),
            "3rd inbound must be rejected to preserve outbound reserve"
        );

        assert!(
            peer_state.register_connection(out1, &so1, false, false),
            "reserved outbound slot 1 must succeed"
        );
        assert!(
            peer_state.register_connection(out2, &so2, false, false),
            "reserved outbound slot 2 must succeed"
        );
        assert_eq!(peer_state.connected_count(), 4);
    }

    #[test]
    fn add_unconnected_peers_caps_single_batch_and_enforces_subnet_quota() {
        let mut peer_state = PeerState::new(10333);
        let cap = peer_state.unconnected_max();

        // Single batch exceeding cap must stay strictly bounded at `cap`.
        let mut batch = Vec::with_capacity(cap + 250);
        for i in 0..(cap + 250) {
            let a = ((i / 250) % 200) + 1;
            let b = (i % 250) + 1;
            // Use public routable space (e.g. 1.x.y.1..250 -> avoid reserved prefixes).
            let octet0 = 20 + (a as u8 % 100);
            let octet1 = b as u8;
            let octet2 = (i % 200) as u8;
            let addr = SocketAddr::new(
                IpAddr::V4(std::net::Ipv4Addr::new(octet0, octet1, octet2, 1)),
                10333,
            );
            batch.push(addr);
        }
        peer_state.add_unconnected_peers(batch);
        assert_eq!(peer_state.unconnected_count(), cap);

        // One /16 subnet must not insert more than MAX_UNCONNECTED_PER_SUBNET entries.
        let mut fresh = PeerState::new(10333);
        let same_subnet: Vec<SocketAddr> = (1..=50u8)
            .map(|c| SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::new(198, 60, c, 1)), 10333))
            .collect();
        fresh.add_unconnected_peers(same_subnet);
        assert_eq!(fresh.unconnected_count(), MAX_UNCONNECTED_PER_SUBNET);

        // Adding a new peer from a fresh subnet when full evicts one existing peer.
        let replacement: SocketAddr = "45.67.89.10:10333".parse().unwrap();
        peer_state.add_unconnected_peers([replacement]);
        assert_eq!(peer_state.unconnected_count(), cap);
        assert!(peer_state.unconnected_peers.contains(&replacement));

        // Taking targets keeps subnet counters consistent so new peers from same subnet fit again.
        let taken = fresh.take_connect_targets(4);
        assert_eq!(taken.len(), 4);
        let refill: Vec<SocketAddr> = (100..=110u8)
            .map(|c| SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::new(198, 60, c, 1)), 10333))
            .collect();
        fresh.add_unconnected_peers(refill);
        assert_eq!(fresh.unconnected_count(), MAX_UNCONNECTED_PER_SUBNET);
    }

    #[test]
    fn spoofed_listen_port_cannot_bypass_dedup_or_drop_live_endpoint_index() {
        let mut peer_state = PeerState::new(10333);
        let cfg = ChannelsConfig {
            max_connections_per_address: 4,
            ..Default::default()
        };
        peer_state.configure(cfg);

        let make_peer = |id: u64, addr: &str, listen_port: u16| {
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            let (rtx, _rrx) = tokio::sync::mpsc::channel(1);
            let pref = PeerRef::new(PeerId(id), tx, rtx);
            let remote_address: SocketAddr = addr.parse().unwrap();
            let snap = RemoteNodeSnapshot {
                remote_address,
                remote_port: remote_address.port(),
                listen_tcp_port: listen_port,
                last_block_index: 0,
                version: 0,
                services: 0,
                timestamp: 0,
            };
            (pref, snap)
        };

        let (peer_b, snap_b) = make_peer(101, "203.0.113.10:50002", 10333);
        let (peer_a, snap_a) = make_peer(102, "203.0.113.10:50001", 50002);
        let remote_b = snap_b.remote_address;
        assert!(peer_state.register_connection(peer_b, &snap_b, false, false));

        // Peer A connects from same IP and spoofs B's real remote port as listen_tcp_port.
        assert!(!peer_state.register_connection(peer_a, &snap_a, false, false));
        assert!(peer_state.connected_endpoint_index.contains_key(&remote_b));

        // Even if another peer shares the same endpoint refcount, unregistering one keeps it.
        peer_state.add_connected_endpoint(remote_b);
        peer_state.unregister_connection(PeerId(101));
        assert_eq!(peer_state.connected_endpoint_index.get(&remote_b), Some(&1));
        peer_state.remove_connected_endpoint(&remote_b);
        assert!(!peer_state.connected_endpoint_index.contains_key(&remote_b));
    }
}
