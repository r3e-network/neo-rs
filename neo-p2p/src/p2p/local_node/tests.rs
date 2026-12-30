//
// tests.rs - Unit tests for local node
//

#![allow(clippy::module_inception)]

use super::state::LocalNode;
use super::*;

mod tests {
    use super::*;
    use crate::p2p::payloads::extensible_payload::ExtensiblePayload;
    use crate::p2p::{BanEntry, DEFAULT_REPUTATION_THRESHOLD, PeerContribution, PeerFault};
    use std::net::{IpAddr, SocketAddr};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn tcp_server_capability_tracks_channels_config() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());

        // No TCP endpoint configured should clear the advertised server capability.
        node.apply_channels_config(&ChannelsConfig::default());
        assert_eq!(node.port(), 0);
        let payload = node.version_payload();
        assert!(
            payload
                .capabilities
                .iter()
                .all(|cap| !matches!(cap, NodeCapability::TcpServer { .. }))
        );

        // Enabling a TCP endpoint should advertise the matching capability and port.
        let config = ChannelsConfig {
            tcp: Some("127.0.0.1:20333".parse().expect("endpoint")),
            ..Default::default()
        };
        node.apply_channels_config(&config);
        assert_eq!(node.port(), 20333);

        let payload = node.version_payload();
        assert!(
            payload
                .capabilities
                .iter()
                .any(|cap| { matches!(cap, NodeCapability::TcpServer { port } if *port == 20333) })
        );
    }

    #[test]
    fn compression_capability_respects_configuration() {
        use crate::p2p::payloads::NodeCapability;

        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());

        let mut config = ChannelsConfig::default();
        node.apply_channels_config(&config);

        // Compression is allowed by default (no DisableCompression capability)
        let payload = node.version_payload();
        assert!(
            !payload
                .capabilities
                .iter()
                .any(|cap| matches!(cap, NodeCapability::DisableCompression))
        );

        config.enable_compression = false;
        node.apply_channels_config(&config);
        let payload = node.version_payload();
        assert!(
            payload
                .capabilities
                .iter()
                .any(|cap| matches!(cap, NodeCapability::DisableCompression))
        );

        let stored = node.config();
        assert_eq!(stored.enable_compression, config.enable_compression);
        assert_eq!(
            stored.min_desired_connections,
            ChannelsConfig::DEFAULT_MIN_DESIRED_CONNECTIONS
        );
        assert_eq!(
            stored.max_connections_per_address,
            ChannelsConfig::DEFAULT_MAX_CONNECTIONS_PER_ADDRESS
        );
    }

    #[test]
    fn allow_new_connection_respects_limits() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings.clone(), 10333, "/agent".to_string());

        let config = ChannelsConfig {
            max_connections: 1,
            max_connections_per_address: 1,
            ..Default::default()
        };
        node.apply_channels_config(&config);

        let version =
            VersionPayload::create(settings.network, 12345, "/peer".to_string(), Vec::new());
        let existing = RemoteNodeSnapshot {
            remote_address: "10.0.0.1:20000".parse().unwrap(),
            remote_port: 20000,
            listen_tcp_port: 20000,
            last_block_index: 0,
            version: version.version,
            services: 0,
            timestamp: 0,
        };
        node.add_peer(
            existing.remote_address,
            Some(existing.listen_tcp_port),
            existing.version,
            existing.services,
            existing.last_block_index,
        );

        let incoming = RemoteNodeSnapshot {
            remote_address: "10.0.0.2:20001".parse().unwrap(),
            remote_port: 20001,
            listen_tcp_port: 20001,
            last_block_index: 0,
            version: version.version,
            services: 0,
            timestamp: 0,
        };

        assert!(!node.allow_new_connection(&incoming, &version));
        assert!(node.allow_new_connection_with_trust(&incoming, &version, true));
        assert!(node.allow_new_connection_with_trust(&existing, &version, true));
    }

    #[test]
    fn pending_inbound_slots_count_toward_connection_caps() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());

        let config = ChannelsConfig {
            max_connections: 2,
            min_desired_connections: 0,
            max_connections_per_address: 1,
            ..Default::default()
        };
        node.apply_channels_config(&config);

        let first: SocketAddr = "203.0.113.5:20301".parse().unwrap();
        let second: SocketAddr = "203.0.113.5:20302".parse().unwrap();
        let third: SocketAddr = "203.0.113.6:20303".parse().unwrap();
        let fourth: SocketAddr = "198.51.100.7:20400".parse().unwrap();

        // A connection that has not sent `version` yet still occupies a slot.
        assert!(node.validate_inbound_connection(&first).is_ok());
        assert_eq!(node.try_reserve_inbound_slot("actor-a", first), Ok(()));
        assert_eq!(node.pending_inbound_count(), 1);
        assert_eq!(node.occupied_connection_slots(), 1);

        // The per-address cap applies before the handshake completes.
        assert_eq!(
            node.try_reserve_inbound_slot("actor-b", second),
            Err("connection limit per address reached")
        );
        assert_eq!(
            node.validate_inbound_connection(&second),
            Err("connection limit per address reached")
        );

        // A different address fits the per-address cap but consumes the global cap.
        assert_eq!(node.try_reserve_inbound_slot("actor-c", third), Ok(()));
        assert_eq!(node.pending_inbound_count(), 2);
        assert_eq!(
            node.validate_inbound_connection(&fourth),
            Err("connection limit reached")
        );

        // Reservations are tracked by actor name until the actor path is known,
        // then released when the connection tears down.
        assert!(node.rename_inbound_slot("actor-a", "/user/remote-a"));
        assert!(node.release_inbound_slot("/user/remote-a"));
        assert!(!node.release_inbound_slot("/user/remote-a"));
        assert_eq!(node.pending_inbound_count(), 1);
    }

    #[test]
    fn test_accept_per_ip_cap() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());
        let config = ChannelsConfig {
            max_connections: 10,
            max_connections_per_address: 1,
            max_connections_per_subnet: 2,
            ..Default::default()
        };
        node.apply_channels_config(&config);
        let a1: SocketAddr = "198.51.100.1:20333".parse().unwrap();
        let a2: SocketAddr = "198.51.100.1:20334".parse().unwrap();
        let b1: SocketAddr = "198.51.100.2:20333".parse().unwrap();
        let c1: SocketAddr = "198.51.100.3:20333".parse().unwrap();
        assert!(node.should_enqueue_inbound(&a1));
        assert_eq!(node.try_reserve_inbound_slot("k1", a1), Ok(()));
        assert!(!node.should_enqueue_inbound(&a2));
        assert!(node.should_enqueue_inbound(&b1));
        assert_eq!(node.try_reserve_inbound_slot("k2", b1), Ok(()));
        assert!(!node.should_enqueue_inbound(&c1));
    }

    #[test]
    fn ban_peer_rejects_inbound_until_unbanned() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());
        let remote: SocketAddr = "198.51.100.10:20333".parse().unwrap();
        let ip = remote.ip();

        assert!(node.validate_inbound_connection(&remote).is_ok());

        node.ban_peer(ip, Duration::from_secs(60), "test ban");

        assert_eq!(
            node.validate_inbound_connection(&remote),
            Err("peer is banned")
        );
        assert!(node.unban_peer(&ip));
        assert!(node.validate_inbound_connection(&remote).is_ok());
    }

    #[test]
    fn bans_read_back_after_a_restart_are_enforced_and_listed() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());
        let running: IpAddr = "198.51.100.12".parse().unwrap();
        let lapsed: IpAddr = "198.51.100.13".parse().unwrap();
        let remote: SocketAddr = "198.51.100.12:20333".parse().unwrap();

        node.ban_peer(running, Duration::from_secs(60), "operator");
        let written = node.banned_entries();
        node.unban_peer(&running);
        assert!(node.banned_entries().is_empty());

        let mut read_back = written;
        read_back.push(BanEntry::new(lapsed, Duration::ZERO, "lapsed"));
        node.restore_bans(read_back);

        assert_eq!(
            node.validate_inbound_connection(&remote),
            Err("peer is banned")
        );
        let banned = node.banned_entries();
        assert_eq!(banned.len(), 1);
        assert_eq!(banned[0].ip, running);
        assert_eq!(banned[0].reason, "operator");
    }

    #[test]
    fn expired_ban_is_not_active_and_cleanup_removes_it() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());
        let remote: SocketAddr = "198.51.100.11:20333".parse().unwrap();
        let ip = remote.ip();

        node.ban_peer(ip, Duration::ZERO, "expired test ban");

        assert!(!node.is_ip_banned(&ip));
        assert_eq!(node.active_ban_count(), 0);
        assert_eq!(node.cleanup_expired_bans(), 1);
        assert_eq!(node.cleanup_expired_bans(), 0);
        assert!(node.validate_inbound_connection(&remote).is_ok());
    }

    #[tokio::test]
    async fn penalize_bans_an_address_once_its_reputation_drops_below_the_threshold() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());
        let remote: SocketAddr = "198.51.100.20:20333".parse().unwrap();
        let ip = remote.ip();

        // One protocol violation (-50) is short of the -100 threshold.
        assert!(!node.penalize(ip, PeerFault::ProtocolViolation, false).await);
        assert!(!node.is_ip_banned(&ip));

        assert!(node.penalize(ip, PeerFault::ProtocolViolation, false).await);
        assert!(node.is_ip_banned(&ip));
        assert_eq!(
            node.validate_inbound_connection(&remote),
            Err("peer is banned")
        );
        assert_eq!(node.active_ban_count(), 1);
    }

    #[tokio::test]
    async fn trusted_peers_are_scored_but_never_banned() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());
        let ip: IpAddr = "198.51.100.21".parse().unwrap();

        for _ in 0..3 {
            assert!(!node.penalize(ip, PeerFault::InvalidBlock, true).await);
        }

        assert!(!node.is_ip_banned(&ip));
        assert_eq!(node.active_ban_count(), 0);
        assert!(
            node.reputation_tracker()
                .is_misbehaving(ip, DEFAULT_REPUTATION_THRESHOLD)
                .await
        );
    }

    #[tokio::test]
    async fn handshake_credit_offsets_a_single_small_fault() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());
        let ip: IpAddr = "198.51.100.22".parse().unwrap();

        // A peer that completed the handshake keeps a small reserve, so one
        // malformed message does not cost it the connection pool access.
        node.reputation_tracker()
            .record_contribution(ip, PeerContribution::HandshakeSuccess)
            .await;
        node.penalize(ip, PeerFault::InvalidMessage, false).await;
        let reputation = node.reputation_tracker().get_reputation(ip).await;

        assert_eq!(
            reputation.score,
            PeerContribution::HandshakeSuccess.reward() + PeerFault::InvalidMessage.penalty()
        );
        assert!(!node.is_ip_banned(&ip));
    }

    #[tokio::test]
    async fn valid_blocks_work_an_address_back_from_a_fault() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());
        let ip: IpAddr = "198.51.100.25".parse().unwrap();
        let mapped: IpAddr = "::ffff:198.51.100.25".parse().unwrap();

        node.penalize(ip, PeerFault::InvalidBlock, false).await;
        for index in 0..10 {
            // Half of the credit arrives under the IPv4-mapped form.
            node.reward(
                if index % 2 == 0 { mapped } else { ip },
                PeerContribution::ValidBlock,
            )
            .await;
        }
        assert_eq!(
            node.reputation_tracker().get_reputation(ip).await.score,
            PeerFault::InvalidBlock.penalty() + 10 * PeerContribution::ValidBlock.reward()
        );

        // Without the credit a second invalid block would reach the threshold.
        assert!(!node.penalize(ip, PeerFault::InvalidBlock, false).await);
        assert!(!node.is_ip_banned(&ip));
    }

    #[test]
    fn banned_address_is_rejected_by_the_handshake_policy() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(Arc::clone(&settings), 10333, "/agent".to_string());
        let remote: SocketAddr = "198.51.100.23:20333".parse().unwrap();

        let version =
            VersionPayload::create(settings.network, 12345, "/peer".to_string(), Vec::new());
        let snapshot = RemoteNodeSnapshot {
            remote_address: remote,
            remote_port: remote.port(),
            listen_tcp_port: remote.port(),
            last_block_index: 0,
            version: version.version,
            services: 0,
            timestamp: 0,
        };

        assert!(node.allow_new_connection(&snapshot, &version));

        node.ban_peer(remote.ip(), Duration::from_secs(60), "test ban");

        assert!(!node.allow_new_connection(&snapshot, &version));
    }

    #[test]
    fn ipv4_mapped_addresses_share_the_ban_of_their_ipv4_form() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());
        let mapped: IpAddr = "::ffff:198.51.100.24".parse().unwrap();
        let plain: IpAddr = "198.51.100.24".parse().unwrap();

        node.ban_peer(mapped, Duration::from_secs(60), "test ban");

        assert!(node.is_ip_banned(&plain));
        assert!(node.unban_peer(&plain));
        assert!(!node.is_ip_banned(&mapped));
    }

    #[test]
    fn broadcast_history_is_bounded() {
        assert_eq!(ChannelsConfig::DEFAULT_BROADCAST_HISTORY_LIMIT, 0);
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());

        let cap = 16;
        let mut config = node.config();
        config.broadcast_history_limit = cap;
        node.apply_channels_config(&config);

        let mut payload = ExtensiblePayload::new();
        payload.valid_block_end = 1;
        let inventory = RelayInventory::Extensible(payload);

        for _ in 0..(cap + 50) {
            node.record_relay(&inventory);
        }

        assert!(
            node.broadcast_history().len() <= cap,
            "broadcast history exceeded configured cap"
        );
    }

    #[test]
    fn broadcast_history_can_be_disabled() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());

        let mut config = node.config();
        config.broadcast_history_limit = 0;
        node.apply_channels_config(&config);

        let mut payload = ExtensiblePayload::new();
        payload.valid_block_end = 1;
        let inventory = RelayInventory::Extensible(payload);

        node.record_relay(&inventory);
        assert!(node.broadcast_history().is_empty());
    }

    #[test]
    fn ipv4_compatible_ipv6_ban_does_not_ban_ipv4() {
        let settings = Arc::new(ProtocolSettings::default());
        let node = LocalNode::new(settings, 10333, "/agent".to_string());
        let compat: IpAddr = "::198.51.100.24".parse().unwrap();
        let plain: IpAddr = "198.51.100.24".parse().unwrap();

        node.ban_peer(compat, Duration::from_secs(60), "test ban");

        assert!(node.is_ip_banned(&compat));
        assert!(!node.is_ip_banned(&plain));
    }

    #[tokio::test]
    async fn update_peer_height_updates_both_peers_and_registered_remote_nodes() {
        let settings = Arc::new(ProtocolSettings::default());
        let network = settings.network;
        let node = Arc::new(LocalNode::new(settings, 10333, "/agent".to_string()));
        let remote: SocketAddr = "127.0.0.1:20333".parse().unwrap();
        let snapshot = RemoteNodeSnapshot {
            remote_address: remote,
            remote_port: 20333,
            listen_tcp_port: 20333,
            last_block_index: 10,
            version: 0,
            services: 1,
            timestamp: 100,
        };
        let (tx, _rx) = mpsc::channel(8);
        let (relay_tx, _relay_rx) = mpsc::channel(8);
        let peer = PeerRef::new(crate::p2p::allocate_peer_id(), tx, relay_tx);
        let version = VersionPayload::create(network, 0, "/neo:3.11.2".to_string(), vec![]);
        node.register_remote_node(peer, snapshot, version);

        node.update_peer_height(&remote, 42);

        let peers = node.remote_nodes();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].last_block_index, 42);
        let registered = node.remote_entries();
        assert_eq!(registered.len(), 1);
        assert_eq!(registered[0].last_block_index(), 42);
        assert_eq!(node.max_peer_block_height(), 42);
        assert_eq!(node.remote_snapshots()[0].last_block_index, 42);

        // Stale lower heights must not regress snapshot.last_block_index.
        node.update_peer_height(&remote, 15);
        assert_eq!(node.remote_nodes()[0].last_block_index, 42);
        assert_eq!(node.remote_entries()[0].last_block_index(), 42);
        assert_eq!(node.max_peer_block_height(), 42);
    }

    #[test]
    fn outbound_peers_excludes_inbound_sessions() {
        let settings = Arc::new(ProtocolSettings::default());
        let network = settings.network;
        let node = LocalNode::new(settings, 10333, "/agent".to_string());
        let inbound_addr: SocketAddr = "198.51.100.10:20333".parse().unwrap();
        let outbound_addr: SocketAddr = "203.0.113.20:20333".parse().unwrap();

        for (addr, inbound) in [(inbound_addr, true), (outbound_addr, false)] {
            let snapshot = RemoteNodeSnapshot {
                remote_address: addr,
                remote_port: 20333,
                listen_tcp_port: 20333,
                last_block_index: 5,
                version: 0,
                services: 1,
                timestamp: 100,
            };
            let (tx, _rx) = mpsc::channel(8);
            let (relay_tx, _relay_rx) = mpsc::channel(8);
            let peer = PeerRef::new(crate::p2p::allocate_peer_id(), tx, relay_tx);
            let version = VersionPayload::create(network, 0, "/neo:3.11.6".to_string(), vec![]);
            node.register_remote_node_with_direction(peer, snapshot, version, inbound);
        }

        assert_eq!(node.outbound_peers(), vec![outbound_addr]);
    }

    #[test]
    fn unregister_old_session_keeps_replacement_peer() {
        let settings = Arc::new(ProtocolSettings::default());
        let network = settings.network;
        let node = LocalNode::new(settings, 10333, "/agent".to_string());
        let addr: SocketAddr = "203.0.113.55:20333".parse().unwrap();

        let (tx1, _rx1) = mpsc::channel(8);
        let (rtx1, _rrx1) = mpsc::channel(8);
        let id1 = crate::p2p::allocate_peer_id();
        let peer1 = PeerRef::new(id1, tx1, rtx1);
        let snap1 = RemoteNodeSnapshot {
            remote_address: addr,
            remote_port: 20333,
            listen_tcp_port: 20333,
            last_block_index: 5000,
            version: 0,
            services: 1,
            timestamp: 100,
        };
        let v = VersionPayload::create(network, 0, "/neo:3.11.6".to_string(), vec![]);
        node.register_remote_node(peer1, snap1, v.clone());
        node.add_peer(addr, Some(20333), 0, 1, 5000);

        let (tx2, _rx2) = mpsc::channel(8);
        let (rtx2, _rrx2) = mpsc::channel(8);
        let id2 = crate::p2p::allocate_peer_id();
        let peer2 = PeerRef::new(id2, tx2, rtx2);
        let snap2 = RemoteNodeSnapshot {
            remote_address: addr,
            remote_port: 20333,
            listen_tcp_port: 20333,
            last_block_index: 10,
            version: 0,
            services: 1,
            timestamp: 200,
        };
        node.register_remote_node(peer2, snap2, v);
        node.add_peer(addr, Some(20333), 0, 1, 10);

        let _ = node.unregister_remote_node(id1);
        assert_eq!(node.connected_peers_count(), 1);
        let nodes = node.remote_nodes();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].last_block_index, 10);
        assert!(nodes[0].timestamp >= 200);
    }

    #[test]
    fn unregister_new_session_restores_surviving_peer() {
        let settings = Arc::new(ProtocolSettings::default());
        let network = settings.network;
        let node = LocalNode::new(settings.clone(), 10333, "/agent".to_string());
        node.apply_channels_config(&ChannelsConfig {
            max_connections_per_address: 1,
            ..Default::default()
        });
        let addr: SocketAddr = "203.0.113.77:20333".parse().unwrap();

        let (tx1, _rx1) = mpsc::channel(8);
        let (rtx1, _rrx1) = mpsc::channel(8);
        let id1 = crate::p2p::allocate_peer_id();
        let peer1 = PeerRef::new(id1, tx1, rtx1);
        let snap1 = RemoteNodeSnapshot {
            remote_address: addr,
            remote_port: 20333,
            listen_tcp_port: 20333,
            last_block_index: 5000,
            version: 0,
            services: 1,
            timestamp: 100,
        };
        let v1 = VersionPayload::create(network, 111, "/neo:3.11.6".to_string(), vec![]);
        node.register_remote_node(peer1, snap1, v1);

        let (tx2, _rx2) = mpsc::channel(8);
        let (rtx2, _rrx2) = mpsc::channel(8);
        let id2 = crate::p2p::allocate_peer_id();
        let peer2 = PeerRef::new(id2, tx2, rtx2);
        let snap2 = RemoteNodeSnapshot {
            remote_address: addr,
            remote_port: 20333,
            listen_tcp_port: 20333,
            last_block_index: 10,
            version: 0,
            services: 1,
            timestamp: 200,
        };
        let v2 = VersionPayload::create(network, 222, "/neo:3.11.6".to_string(), vec![]);
        node.register_remote_node(peer2, snap2, v2);

        let _ = node.unregister_remote_node(id2);
        assert_eq!(node.connected_peers_count(), 1);
        let nodes = node.remote_nodes();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].last_block_index, 5000);

        node.update_peer_height(&addr, 5050);
        assert_eq!(node.remote_nodes()[0].last_block_index, 5050);

        let _ = node.unregister_remote_node(id1);
        assert_eq!(node.connected_peers_count(), 0);
        assert!(node.remote_nodes().is_empty());

        let v3 = VersionPayload::create(network, 333, "/neo:3.11.6".to_string(), vec![]);
        let snap3 = RemoteNodeSnapshot {
            remote_address: addr,
            remote_port: 20333,
            listen_tcp_port: 20333,
            last_block_index: 1,
            version: 0,
            services: 1,
            timestamp: 300,
        };
        assert!(node.allow_new_connection(&snap3, &v3));
    }

    #[test]
    fn concurrent_add_remove_keeps_ip_index_synced() {
        let settings = Arc::new(ProtocolSettings::default());
        let network = settings.network;
        let node = Arc::new(LocalNode::new(settings, 10333, "/agent".to_string()));
        node.apply_channels_config(&ChannelsConfig {
            max_connections_per_address: 1,
            ..Default::default()
        });
        let addr: SocketAddr = "198.51.100.44:20333".parse().unwrap();

        let mut handles = Vec::new();
        for tid in 0..4u32 {
            let n = Arc::clone(&node);
            handles.push(std::thread::spawn(move || {
                for i in 0..500u32 {
                    if (tid + i) % 2 == 0 {
                        n.add_peer(addr, Some(20333), 0, 1, i);
                    } else {
                        let _ = n.remove_peer(&addr);
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let _ = node.remove_peer(&addr);
        assert_eq!(node.connected_peers_count(), 0);
        let snap = RemoteNodeSnapshot {
            remote_address: addr,
            remote_port: 20333,
            listen_tcp_port: 20333,
            last_block_index: 1,
            version: 0,
            services: 1,
            timestamp: 100,
        };
        let v = VersionPayload::create(network, 999, "/neo:3.11.6".to_string(), vec![]);
        assert!(node.allow_new_connection(&snap, &v));
    }

    #[test]
    fn inbound_promotion_is_atomic() {
        let settings = Arc::new(ProtocolSettings::default());
        let network = settings.network;
        let node = Arc::new(LocalNode::new(settings, 10333, "/agent".to_string()));
        node.apply_channels_config(&ChannelsConfig {
            max_connections: 1,
            max_connections_per_address: 1,
            ..Default::default()
        });
        let addr: SocketAddr = "198.51.100.88:20333".parse().unwrap();

        let (tx, _rx) = mpsc::channel(8);
        let (rtx, _rrx) = mpsc::channel(8);
        let id = crate::p2p::allocate_peer_id();
        let peer = PeerRef::new(id, tx, rtx);
        let slot_key = peer.label();
        let snap = RemoteNodeSnapshot {
            remote_address: addr,
            remote_port: 20333,
            listen_tcp_port: 20333,
            last_block_index: 1,
            version: 0,
            services: 1,
            timestamp: 100,
        };
        let v = VersionPayload::create(network, 1, "/neo:3.11.6".to_string(), vec![]);

        assert_eq!(node.try_reserve_inbound_slot(&slot_key, addr), Ok(()));
        assert!(node.try_reserve_inbound_slot("other", addr).is_err());
        assert!(node.allow_new_connection_for_peer(&snap, &v, false, Some(&slot_key)));
        node.register_remote_node_with_direction(peer, snap.clone(), v.clone(), true);
        assert_eq!(node.pending_inbound_count(), 0);
        assert_eq!(node.connected_peers_count(), 1);
        assert_eq!(node.occupied_connection_slots(), 1);
        assert!(node.try_reserve_inbound_slot("other", addr).is_err());
        let _ = node.unregister_remote_node(id);

        for round in 0..200u32 {
            let (tx, _rx) = mpsc::channel(8);
            let (rtx, _rrx) = mpsc::channel(8);
            let id = crate::p2p::allocate_peer_id();
            let peer = PeerRef::new(id, tx, rtx);
            let slot_key = peer.label();
            assert_eq!(node.try_reserve_inbound_slot(&slot_key, addr), Ok(()));

            let barrier = Arc::new(std::sync::Barrier::new(2));
            let n = Arc::clone(&node);
            let b = Arc::clone(&barrier);
            let t = std::thread::spawn(move || {
                b.wait();
                n.try_reserve_inbound_slot("intruder", addr)
            });
            let v_round =
                VersionPayload::create(network, round + 10, "/neo:3.11.6".to_string(), vec![]);
            barrier.wait();
            node.register_remote_node_with_direction(peer, snap.clone(), v_round, true);

            assert!(t.join().unwrap().is_err());
            assert_eq!(node.occupied_connection_slots(), 1);
            assert_eq!(node.pending_inbound_count(), 0);
            let _ = node.unregister_remote_node(id);
        }
    }

    #[test]
    fn remote_node_snapshot_touch_is_monotonic() {
        let mut snap = RemoteNodeSnapshot {
            remote_address: "127.0.0.1:20333".parse().unwrap(),
            remote_port: 20333,
            listen_tcp_port: 20333,
            last_block_index: 20,
            version: 0,
            services: 1,
            timestamp: 500,
        };
        snap.touch(10, 100);
        assert_eq!(snap.last_block_index, 20);
        assert_eq!(snap.timestamp, 500);
    }
}
