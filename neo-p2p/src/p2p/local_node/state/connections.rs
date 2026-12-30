//! Connection admission, slot reservation, peer banning, and props for `LocalNode`.

use super::*;

impl LocalNode {
    /// Marks `endpoint` as having a connection attempt in flight.
    pub fn track_pending(&self, endpoint: SocketAddr) {
        self.pending_connections.write().insert(endpoint);
    }

    /// Clears the in-flight marker for `endpoint`.
    pub fn clear_pending(&self, endpoint: &SocketAddr) {
        self.pending_connections.write().remove(endpoint);
    }

    /// Returns true while a connection attempt to `endpoint` is in flight.
    pub fn is_pending(&self, endpoint: &SocketAddr) -> bool {
        self.pending_connections.read().contains(endpoint)
    }

    // SECURITY: Pre-Version inbound connection reservations

    /// Returns the number of accepted inbound connections that have not yet
    /// registered (no `version` exchanged).
    pub fn pending_inbound_count(&self) -> usize {
        self.pending_inbound.read().len()
    }

    /// Returns the total number of connection slots in use, counting both
    /// registered peers and pre-Version inbound reservations.
    pub fn occupied_connection_slots(&self) -> usize {
        self.connected_peers_count() + self.pending_inbound_count()
    }

    /// Counts pre-Version inbound reservations originating from `ip`.
    pub(super) fn pending_inbound_for_ip(&self, ip: IpAddr) -> usize {
        self.pending_inbound
            .read()
            .values()
            .filter(|addr| Self::normalize_ip(**addr) == ip)
            .count()
    }

    /// Reserves a connection slot for an accepted inbound connection before any
    /// remote node actor, reader task, or frame buffer is created.
    ///
    /// `key` must uniquely identify the connection (the pre-spawn actor name is
    /// renamed to the actor path via [`Self::rename_inbound_slot`] once known).
    /// Enforces both the global and the per-address connection caps against
    /// registered peers plus other pending reservations.
    pub fn try_reserve_inbound_slot(
        &self,
        key: &str,
        remote: SocketAddr,
    ) -> Result<(), &'static str> {
        let config = self.config();
        let remote_ip = Self::normalize_ip(remote);

        // Read the registered counts first so the pending lock is never held
        // while acquiring the registry lock (keeps a single lock order).
        let subnet_bucket_key = (!remote_ip.is_loopback() && config.max_connections_per_subnet > 0)
            .then(|| Self::subnet_bucket(remote_ip));
        let (established_total, established_inbound, established_for_ip, established_for_subnet) = {
            let registry = self.registry.read();
            let total = registry.peers.len();
            let inbound = registry
                .remote_nodes
                .values()
                .filter(|entry| entry.inbound)
                .count();
            let for_ip = registry.peers_by_ip.get(&remote_ip).map_or(0, HashSet::len);
            let for_subnet = subnet_bucket_key.map_or(0, |bucket| {
                registry
                    .peers_by_ip
                    .iter()
                    .filter(|(ip, _)| Self::subnet_bucket(**ip) == bucket)
                    .map(|(_, peers)| peers.len())
                    .sum()
            });
            (total, inbound, for_ip, for_subnet)
        };

        let mut pending = self.pending_inbound.write();

        if config.max_connections > 0 {
            if established_total + pending.len() >= config.max_connections {
                return Err("connection limit reached");
            }
            if established_inbound + pending.len() >= config.max_inbound_connections() {
                return Err("inbound connection limit reached");
            }
        }

        if config.max_connections_per_address > 0 {
            let reserved_for_ip = pending
                .values()
                .filter(|addr| Self::normalize_ip(**addr) == remote_ip)
                .count();
            if established_for_ip + reserved_for_ip >= config.max_connections_per_address {
                return Err("connection limit per address reached");
            }
        }

        if let Some(bucket) = subnet_bucket_key {
            let reserved_for_subnet = pending
                .values()
                .filter(|addr| Self::subnet_bucket(Self::normalize_ip(**addr)) == bucket)
                .count();
            if established_for_subnet + reserved_for_subnet >= config.max_connections_per_subnet {
                return Err("connection limit per subnet reached");
            }
        }

        pending.insert(key.to_string(), remote);
        Ok(())
    }

    #[inline]
    fn subnet_bucket(ip: IpAddr) -> u64 {
        match ip {
            IpAddr::V4(v4) => {
                let o = v4.octets();
                u64::from(u16::from_be_bytes([o[0], o[1]]))
            }
            IpAddr::V6(v6) => {
                let s = v6.segments();
                (1u64 << 48) | (u64::from(s[0]) << 32) | (u64::from(s[1]) << 16) | u64::from(s[2])
            }
        }
    }

    /// Re-keys an inbound reservation once the remote node actor name is known.
    /// Returns true when the reservation was found and moved.
    pub fn rename_inbound_slot(&self, from: &str, to: &str) -> bool {
        if from == to {
            return true;
        }
        let mut pending = self.pending_inbound.write();
        match pending.remove(from) {
            Some(remote) => {
                pending.insert(to.to_string(), remote);
                true
            }
            None => false,
        }
    }

    /// Releases an inbound reservation, returning true when a slot was freed.
    pub fn release_inbound_slot(&self, key: &str) -> bool {
        self.pending_inbound.write().remove(key).is_some()
    }

    // SECURITY: Rate limiting, ban list, and reputation methods

    /// Checks if an inbound connection should be allowed based on rate limits.
    /// Returns true if the connection is within the allowed rate.
    pub fn check_inbound_rate_limit(&self) -> bool {
        self.inbound_rate_limiter.write().acquire()
    }

    /// Returns the current number of available tokens in the rate limiter.
    pub fn inbound_rate_limit_tokens(&self) -> f64 {
        self.inbound_rate_limiter.read().available_tokens()
    }

    /// Checks if the given IP address is banned.
    pub fn is_ip_banned(&self, ip: &IpAddr) -> bool {
        self.ban_list
            .read()
            .is_banned(&Self::normalize_ip_addr(*ip))
    }

    /// Records a fault committed by the peer behind `ip` and bans the address
    /// once its reputation has reached [`DEFAULT_REPUTATION_THRESHOLD`].
    ///
    /// Trusted peers are scored like everyone else but never banned by this
    /// path: an operator-pinned seed must not be silenced by a scoring mistake.
    /// Returns true when the address was banned.
    pub async fn penalize(&self, ip: IpAddr, fault: PeerFault, trusted: bool) -> bool {
        let ip = Self::normalize_ip_addr(ip);
        let reputation = self.reputation_tracker.record_fault(ip, fault).await;

        if trusted || !reputation.is_misbehaving(DEFAULT_REPUTATION_THRESHOLD) {
            return false;
        }

        self.ban_peer(
            ip,
            BASE_BAN_DURATION,
            format!("reputation {} after {}", reputation.score, fault.label()),
        );
        // Immediately evict all live sessions belonging to the banned address/prefix
        // (matching `LocalNodeCommand::BanPeer`) so sibling connections cannot stay up.
        let banned_key = crate::p2p::peer_policy::ban_key_ip(ip);
        for entry in self.remote_entries() {
            if crate::p2p::peer_policy::ban_key_ip(entry.snapshot.remote_address.ip()) == banned_key
            {
                let _ = entry
                    .peer
                    .try_send(crate::p2p::RemoteNodeCommand::Disconnect {
                        reason: "banned".to_string(),
                        fault: None,
                    });
            }
        }
        true
    }

    /// Credits a contribution to the peer behind `ip`, so a peer that delivers
    /// useful inventory works its way back from an earlier fault.
    pub async fn reward(&self, ip: IpAddr, contribution: PeerContribution) {
        let ip = Self::normalize_ip_addr(ip);
        self.reputation_tracker
            .record_contribution(ip, contribution)
            .await;
    }

    /// Bans a peer for the specified duration with a reason.
    pub fn ban_peer(&self, ip: IpAddr, duration: Duration, reason: impl Into<String>) {
        let reason_str: String = reason.into();
        let ip = Self::normalize_ip_addr(ip);
        warn!(target: "neo", ip = %ip, reason = %reason_str, "banning peer");
        self.ban_list.write().ban(ip, duration, reason_str);
    }

    /// Unbans a peer and returns true if they were banned.
    pub fn unban_peer(&self, ip: &IpAddr) -> bool {
        self.ban_list.write().unban(&Self::normalize_ip_addr(*ip))
    }

    /// Returns the bans still in force.
    pub fn banned_entries(&self) -> Vec<BanEntry> {
        self.ban_list
            .read()
            .active_bans()
            .into_iter()
            .cloned()
            .collect()
    }

    /// Replaces the list with bans read back after a restart.
    pub fn restore_bans(&self, entries: Vec<BanEntry>) {
        *self.ban_list.write() = BanList::restore(entries);
    }

    /// Returns the number of active bans.
    pub fn active_ban_count(&self) -> usize {
        self.ban_list.read().active_ban_count()
    }

    /// Cleans up expired bans and returns the count of removed entries.
    pub fn cleanup_expired_bans(&self) -> usize {
        self.ban_list.write().cleanup_expired()
    }

    /// Returns a reference to the reputation tracker.
    pub fn reputation_tracker(&self) -> Arc<PeerReputationTracker> {
        Arc::clone(&self.reputation_tracker)
    }

    /// Returns `(inbound_count, outbound_count)` across currently registered peers.
    pub fn connection_direction_counts(&self) -> (usize, usize) {
        let mut inbound = 0_usize;
        let mut outbound = 0_usize;
        for entry in self.registry.read().remote_nodes.values() {
            if entry.inbound {
                inbound = inbound.saturating_add(1);
            } else {
                outbound = outbound.saturating_add(1);
            }
        }
        (inbound, outbound)
    }

    /// Validates if a connection should be accepted based on all security checks.
    /// Returns Ok(()) if the connection is allowed, Err(reason) if rejected.
    pub fn validate_inbound_connection(&self, remote: &SocketAddr) -> Result<(), &'static str> {
        let ip = remote.ip();

        // Check ban list BEFORE consuming global inbound rate-limit tokens so
        // a single banned flooder cannot starve honest inbound peers.
        if self.is_ip_banned(&ip) {
            return Err("peer is banned");
        }

        // Check existing connection count against limit. Pre-Version inbound
        // reservations count so withholding `version` cannot bypass the caps.
        let config = self.config();
        let remote_ip = Self::normalize_ip(*remote);
        {
            let registry = self.registry.read();
            if config.max_connections > 0 {
                let current = registry.peers.len() + self.pending_inbound_count();
                if current >= config.max_connections {
                    return Err("connection limit reached");
                }
                let established_inbound = registry
                    .remote_nodes
                    .values()
                    .filter(|entry| entry.inbound)
                    .count();
                if established_inbound + self.pending_inbound_count()
                    >= config.max_inbound_connections()
                {
                    return Err("inbound connection limit reached");
                }
            }

            // SECURITY: Enforce the per-address and per-subnet caps during acceptance,
            // not only after the Version handshake, so pre-Version connections cannot
            // exhaust inbound slots from a single IPv6 /48 or IPv4 /16 subnet.
            if config.max_connections_per_address > 0 {
                let established = registry.peers_by_ip.get(&remote_ip).map_or(0, HashSet::len);
                if established + self.pending_inbound_for_ip(remote_ip)
                    >= config.max_connections_per_address
                {
                    return Err("connection limit per address reached");
                }
            }
            if !remote_ip.is_loopback() && config.max_connections_per_subnet > 0 {
                let bucket = Self::subnet_bucket(remote_ip);
                let established: usize = registry
                    .peers_by_ip
                    .iter()
                    .filter(|(ip, _)| Self::subnet_bucket(**ip) == bucket)
                    .map(|(_, peers)| peers.len())
                    .sum();
                let reserved = self
                    .pending_inbound
                    .read()
                    .values()
                    .filter(|addr| Self::subnet_bucket(Self::normalize_ip(**addr)) == bucket)
                    .count();
                if established + reserved >= config.max_connections_per_subnet {
                    return Err("connection limit per subnet reached");
                }
            }
        }

        // Check rate limit only after rejecting banned/over-cap peers.
        if !self.check_inbound_rate_limit() {
            return Err("rate limit exceeded");
        }

        Ok(())
    }

    /// Cheap pre-enqueue guard invoked directly in the TCP accept loop before
    /// placing `InboundTcpAccepted` onto the shared `LocalNode` control mailbox.
    /// Does not consume rate-limit tokens (which are enforced on handoff).
    pub fn should_enqueue_inbound(&self, remote: &SocketAddr) -> bool {
        if self.is_ip_banned(&remote.ip()) || crate::p2p::validate_peer_endpoint(remote).is_err() {
            return false;
        }
        let config = self.config();
        let remote_ip = Self::normalize_ip(*remote);
        let registry = self.registry.read();
        if config.max_connections > 0 {
            if registry.peers.len() + self.pending_inbound_count() >= config.max_connections {
                return false;
            }
            let established_inbound = registry
                .remote_nodes
                .values()
                .filter(|entry| entry.inbound)
                .count();
            if established_inbound + self.pending_inbound_count()
                >= config.max_inbound_connections()
            {
                return false;
            }
        }
        if config.max_connections_per_address > 0 {
            let established = registry.peers_by_ip.get(&remote_ip).map_or(0, HashSet::len);
            if established + self.pending_inbound_for_ip(remote_ip)
                >= config.max_connections_per_address
            {
                return false;
            }
        }
        if !remote_ip.is_loopback() && config.max_connections_per_subnet > 0 {
            let bucket = Self::subnet_bucket(remote_ip);
            let established: usize = registry
                .peers_by_ip
                .iter()
                .filter(|(ip, _)| Self::subnet_bucket(**ip) == bucket)
                .map(|(_, peers)| peers.len())
                .sum();
            let reserved = self
                .pending_inbound
                .read()
                .values()
                .filter(|addr| Self::subnet_bucket(Self::normalize_ip(**addr)) == bucket)
                .count();
            if established + reserved >= config.max_connections_per_subnet {
                return false;
            }
        }
        true
    }
}

/// RAII guard that releases a pre-reserved inbound connection slot on drop
/// unless ownership is transferred to a spawned `RemoteNode` task.
#[derive(Debug)]
pub struct InboundSlotGuard {
    state: Arc<LocalNode>,
    key: Option<String>,
}

impl InboundSlotGuard {
    /// Wraps a slot reservation already recorded on `state` under `key`.
    pub fn new(state: Arc<LocalNode>, key: String) -> Self {
        Self {
            state,
            key: Some(key),
        }
    }

    /// Transfers ownership of the slot reservation to the caller without releasing it.
    pub fn disarm(&mut self) {
        self.key = None;
    }
}

impl Drop for InboundSlotGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.state.release_inbound_slot(&key);
        }
    }
}
