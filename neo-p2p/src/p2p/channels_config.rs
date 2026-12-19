//! Mirror of `Neo.Network.P2P.ChannelsConfig`.
//!
//! The C# implementation exposes a simple configuration object used when
//! bootstrapping the `LocalNode`.  It primarily controls connection limits and
//! whether compression is enabled.  We provide an equivalent Rust structure so
//! higher layers can depend on the same semantics during the porting effort.

use std::net::SocketAddr;
use std::time::Duration;

// FrameConfig and PeerConnection moved to neo-node (Phase 2 refactoring)
// Runtime-dependent methods have been removed from this configuration struct.

/// Configuration used to bootstrap the local P2P node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelsConfig {
    /// TCP listener endpoint (optional – matches C# nullable `IPEndPoint`).
    pub tcp: Option<SocketAddr>,
    /// Whether compression is enabled for the link.
    pub enable_compression: bool,
    /// Minimum number of peers we would like to stay connected to.
    pub min_desired_connections: usize,
    /// Hard cap on simultaneously connected peers.
    pub max_connections: usize,
    /// Maximum simultaneous connections allowed from the same address.
    pub max_connections_per_address: usize,
    /// Maximum simultaneous connections allowed from the same `/16` (IPv4) or
    /// `/48` (IPv6) subnet prefix (anti-eclipse protection; loopback/trusted exempt).
    pub max_connections_per_subnet: usize,
    /// Number of inventory hashes we keep track of to avoid duplicates.
    pub max_known_hashes: usize,
    /// Maximum number of recent broadcasts to retain for diagnostics (0 disables retention).
    pub broadcast_history_limit: usize,
    /// Handshake receive timeout.
    pub handshake_timeout: Duration,
    /// Active-session receive timeout.
    pub read_timeout_active: Duration,
    /// Write timeout applied to outbound messages.
    pub write_timeout: Duration,
    /// Maximum time to wait for a socket shutdown during teardown.
    pub shutdown_timeout: Duration,
}

impl ChannelsConfig {
    /// Default compression behaviour (mirrors `ChannelsConfig.DefaultEnableCompression`).
    pub const DEFAULT_ENABLE_COMPRESSION: bool = true;
    /// Default minimum desired connections (mirrors C# constant).
    pub const DEFAULT_MIN_DESIRED_CONNECTIONS: usize = 10;
    /// Default maximum number of concurrent peers (4 × minimum).
    pub const DEFAULT_MAX_CONNECTIONS: usize = Self::DEFAULT_MIN_DESIRED_CONNECTIONS * 4;
    /// Default per-address connection cap (mirrors `DefaultMaxConnectionsPerAddress`).
    pub const DEFAULT_MAX_CONNECTIONS_PER_ADDRESS: usize = 3;
    /// Default anti-eclipse per-subnet connection cap (`/16` IPv4, `/48` IPv6).
    pub const DEFAULT_MAX_CONNECTIONS_PER_SUBNET: usize = 12;
    /// Default size of the known-hash cache.
    pub const DEFAULT_MAX_KNOWN_HASHES: usize = 1000;
    /// Default number of broadcast history entries to retain (0 disables retention).
    pub const DEFAULT_BROADCAST_HISTORY_LIMIT: usize = 0;
    /// Default handshake receive timeout.
    pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
    /// Default active read timeout.
    pub const DEFAULT_READ_TIMEOUT_ACTIVE: Duration = Duration::from_secs(120);
    /// Default write timeout.
    pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
    /// Default shutdown timeout.
    pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

    /// Creates a new configuration with optional overrides.
    pub fn new(tcp: Option<SocketAddr>) -> Self {
        Self {
            tcp,
            ..Self::default()
        }
    }

    /// Maximum number of untrusted inbound connections permitted after
    /// reserving outbound slots so inbound flooding cannot starve outbound
    /// dialing. Returns `usize::MAX` when `max_connections == 0` (unlimited).
    #[must_use]
    pub fn max_inbound_connections(&self) -> usize {
        if self.max_connections == 0 {
            return usize::MAX;
        }
        let outbound_reserve = self.min_desired_connections.min(self.max_connections / 2);
        self.max_connections.saturating_sub(outbound_reserve)
    }
}

impl Default for ChannelsConfig {
    fn default() -> Self {
        Self {
            tcp: None,
            enable_compression: Self::DEFAULT_ENABLE_COMPRESSION,
            min_desired_connections: Self::DEFAULT_MIN_DESIRED_CONNECTIONS,
            max_connections: Self::DEFAULT_MAX_CONNECTIONS,
            max_connections_per_address: Self::DEFAULT_MAX_CONNECTIONS_PER_ADDRESS,
            max_connections_per_subnet: Self::DEFAULT_MAX_CONNECTIONS_PER_SUBNET,
            max_known_hashes: Self::DEFAULT_MAX_KNOWN_HASHES,
            broadcast_history_limit: Self::DEFAULT_BROADCAST_HISTORY_LIMIT,
            handshake_timeout: Self::DEFAULT_HANDSHAKE_TIMEOUT,
            read_timeout_active: Self::DEFAULT_READ_TIMEOUT_ACTIVE,
            write_timeout: Self::DEFAULT_WRITE_TIMEOUT,
            shutdown_timeout: Self::DEFAULT_SHUTDOWN_TIMEOUT,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_has_expected_values() {
        let config = ChannelsConfig::default();
        assert!(config.enable_compression);
        assert_eq!(config.min_desired_connections, 10);
        assert_eq!(config.max_connections, 40);
    }

    #[test]
    fn new_config_with_tcp() {
        let addr: SocketAddr = "127.0.0.1:10333".parse().unwrap();
        let config = ChannelsConfig::new(Some(addr));
        assert_eq!(config.tcp, Some(addr));
    }
}
