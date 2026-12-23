//! Integration tests for [`LocalNode`](neo_p2p::p2p::LocalNode) inventory and payload relay.

use neo_p2p::MessageCommand;
use neo_p2p::p2p::capabilities::NodeCapability;
use neo_p2p::p2p::payloads::{VersionPayload, extensible_payload::ExtensiblePayload};
use neo_p2p::p2p::{
    ChannelsConfig, LocalNode, LocalNodeActor, LocalNodeCommand, LocalNodeHandle, PeerCommand,
    PeerRef, RelayInventory, RemoteNodeCommand, RemoteNodeSnapshot, allocate_peer_id,
};
use neo_protocol::protocol_settings::ProtocolSettings;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

fn make_peer() -> (PeerRef, mpsc::Receiver<RemoteNodeCommand>) {
    let (tx, rx) = mpsc::channel(64);
    let (relay_tx, _relay_rx) = mpsc::channel(16);
    (PeerRef::new(allocate_peer_id(), tx, relay_tx), rx)
}

fn peer_version(settings: &ProtocolSettings) -> VersionPayload {
    VersionPayload::create(
        settings.network,
        42,
        "/peer".to_string(),
        vec![
            NodeCapability::FullNode { start_height: 0 },
            NodeCapability::tcp_server(20333),
        ],
    )
}

fn peer_snapshot(version: &VersionPayload) -> RemoteNodeSnapshot {
    RemoteNodeSnapshot {
        remote_address: "10.0.0.9:40000".parse().expect("remote address"),
        remote_port: 40000,
        listen_tcp_port: 20333,
        last_block_index: 0,
        version: version.version,
        services: 0,
        timestamp: 1,
    }
}

fn extensible_inventory() -> RelayInventory {
    let mut payload = ExtensiblePayload::new();
    payload.category = "dBFT".to_string();
    payload.valid_block_end = 1;
    RelayInventory::Extensible(payload)
}

async fn unconnected_count(local: &LocalNodeHandle) -> usize {
    let (reply_tx, reply_rx) = oneshot::channel();
    local
        .tell(LocalNodeCommand::UnconnectedCount { reply: reply_tx })
        .expect("query unconnected count");
    reply_rx.await.expect("unconnected count")
}

async fn connecting_peers(local: &LocalNodeHandle) -> Vec<std::net::SocketAddr> {
    let (reply_tx, reply_rx) = oneshot::channel();
    local
        .try_peer(PeerCommand::QueryConnectingPeers { reply: reply_tx })
        .expect("query connecting peers");
    reply_rx.await.expect("connecting peers")
}

#[tokio::test]
async fn relay_directly_announces_inventory_to_remote_nodes() {
    let settings = Arc::new(ProtocolSettings::default());
    let node = Arc::new(LocalNode::new(
        settings.clone(),
        10333,
        "/agent".to_string(),
    ));
    let shutdown = CancellationToken::new();
    let (local, task) = LocalNodeActor::spawn(node.clone(), shutdown.child_token());

    let (probe, mut rx) = make_peer();
    let version = peer_version(&settings);
    node.register_remote_node(probe, peer_snapshot(&version), version);

    local
        .relay_directly(extensible_inventory(), None)
        .expect("send relay command");

    let command = timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for relay command")
        .expect("relay command");

    assert!(matches!(
        command,
        RemoteNodeCommand::RelayHash {
            inventory_type: neo_p2p::p2p::InventoryType::Extensible,
            ..
        }
    ));

    shutdown.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn send_directly_pushes_full_inventory_to_remote_nodes() {
    let settings = Arc::new(ProtocolSettings::default());
    let node = Arc::new(LocalNode::new(
        settings.clone(),
        10333,
        "/agent".to_string(),
    ));
    let shutdown = CancellationToken::new();
    let (local, task) = LocalNodeActor::spawn(node.clone(), shutdown.child_token());

    let (probe, mut rx) = make_peer();
    let version = peer_version(&settings);
    node.register_remote_node(probe, peer_snapshot(&version), version);

    local
        .send_directly(extensible_inventory(), None)
        .expect("send direct command");

    let command = timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for send command")
        .expect("send command");

    assert!(matches!(
        command,
        RemoteNodeCommand::SendFullNode(ref msg)
            if matches!(
                msg.payload,
                neo_p2p::p2p::ProtocolMessage::Extensible(_)
            )
    ));

    shutdown.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn address_book_ignores_peers_without_tcp_server_capability() {
    let settings = Arc::new(ProtocolSettings::default());
    let node = Arc::new(LocalNode::new(
        settings.clone(),
        10333,
        "/agent".to_string(),
    ));

    let (probe, _rx) = make_peer();
    let version = VersionPayload::create(
        settings.network,
        99,
        "/peer".to_string(),
        vec![NodeCapability::FullNode { start_height: 0 }],
    );
    let snapshot = RemoteNodeSnapshot {
        remote_address: "10.0.0.10:40001".parse().expect("remote address"),
        remote_port: 40001,
        listen_tcp_port: 0,
        last_block_index: 0,
        version: version.version,
        services: 0,
        timestamp: 1,
    };
    node.register_remote_node(probe, snapshot, version);

    assert!(node.address_book().is_empty());
}

#[tokio::test]
async fn register_remote_node_updates_and_clears_per_ip_connection_index() {
    let settings = Arc::new(ProtocolSettings::default());
    let node = Arc::new(LocalNode::new(
        settings.clone(),
        10333,
        "/agent".to_string(),
    ));
    node.apply_channels_config(&ChannelsConfig {
        max_connections: 10,
        max_connections_per_address: 1,
        ..Default::default()
    });

    let (probe, _rx) = make_peer();
    let probe_id = probe.id();
    let version_a = VersionPayload::create(
        settings.network,
        node.nonce.wrapping_add(1),
        "/peer-a".to_string(),
        Vec::new(),
    );
    let registered = RemoteNodeSnapshot {
        remote_address: "10.0.0.11:40001".parse().expect("registered address"),
        remote_port: 40001,
        listen_tcp_port: 20333,
        last_block_index: 0,
        version: version_a.version,
        services: 0,
        timestamp: 1,
    };
    node.register_remote_node(probe, registered.clone(), version_a);

    let version_b = VersionPayload::create(
        settings.network,
        node.nonce.wrapping_add(2),
        "/peer-b".to_string(),
        Vec::new(),
    );
    let incoming = RemoteNodeSnapshot {
        remote_address: "10.0.0.11:40002".parse().expect("incoming address"),
        remote_port: 40002,
        listen_tcp_port: 30333,
        last_block_index: 0,
        version: version_b.version,
        services: 0,
        timestamp: 1,
    };

    assert!(!node.allow_new_connection(&incoming, &version_b));
    assert_eq!(
        node.unregister_remote_node(probe_id)
            .expect("registered remote node")
            .remote_address,
        registered.remote_address
    );
    assert!(node.allow_new_connection(&incoming, &version_b));
}

#[tokio::test]
async fn timer_elapsed_with_connected_peers_uses_getaddr_without_seeding() {
    let settings = Arc::new(ProtocolSettings::default());
    let node = Arc::new(LocalNode::new(
        settings.clone(),
        10333,
        "/agent".to_string(),
    ));
    node.set_seed_list(vec!["127.0.0.2:20333".to_string()]);

    let shutdown = CancellationToken::new();
    let (local, task) = LocalNodeActor::spawn(node.clone(), shutdown.child_token());

    local
        .configure(ChannelsConfig {
            min_desired_connections: 2,
            ..Default::default()
        })
        .expect("configure");

    let (probe, mut rx) = make_peer();
    let version = peer_version(&settings);
    let (reply_tx, reply_rx) = oneshot::channel();
    local
        .try_peer(PeerCommand::ConnectionEstablished {
            peer: probe,
            snapshot: peer_snapshot(&version),
            is_trusted: false,
            inbound: false,
            version,
            reply: reply_tx,
        })
        .expect("register connected peer");
    assert!(reply_rx.await.expect("reply"));

    local.trigger_timer().expect("trigger timer");

    let command = timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for getaddr")
        .expect("command");
    match command {
        RemoteNodeCommand::Send(message) => assert_eq!(message.command(), MessageCommand::GetAddr),
        other => panic!("expected getaddr send, got {other:?}"),
    }

    assert_eq!(
        unconnected_count(&local).await,
        0,
        "connected peers should suppress seed fallback"
    );

    shutdown.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn timer_elapsed_does_not_request_more_peers_when_unconnected_pool_is_non_empty() {
    let settings = Arc::new(ProtocolSettings::default());
    let node = Arc::new(LocalNode::new(
        settings.clone(),
        10333,
        "/agent".to_string(),
    ));
    let shutdown = CancellationToken::new();
    let (local, task) = LocalNodeActor::spawn(node.clone(), shutdown.child_token());

    local
        .configure(ChannelsConfig {
            min_desired_connections: 2,
            ..Default::default()
        })
        .expect("configure");

    let (probe, mut rx) = make_peer();
    let version = peer_version(&settings);
    let (reply_tx, reply_rx) = oneshot::channel();
    local
        .try_peer(PeerCommand::ConnectionEstablished {
            peer: probe,
            snapshot: peer_snapshot(&version),
            is_trusted: false,
            inbound: false,
            version,
            reply: reply_tx,
        })
        .expect("register connected peer");
    assert!(reply_rx.await.expect("reply"));

    local
        .add_unconnected_peers(vec!["127.0.0.2:20333".parse().expect("endpoint")])
        .expect("add unconnected peer");

    while rx.try_recv().is_ok() {}

    local.trigger_timer().expect("trigger timer");

    let result = timeout(Duration::from_millis(300), rx.recv()).await;
    assert!(
        result.is_err(),
        "existing unconnected peers should suppress getaddr discovery"
    );

    shutdown.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn timer_elapsed_drops_endpoint_when_connect_attempt_is_rejected() {
    let settings = Arc::new(ProtocolSettings::default());
    let node = Arc::new(LocalNode::new(
        settings.clone(),
        10333,
        "/agent".to_string(),
    ));
    let shutdown = CancellationToken::new();
    let (local, task) = LocalNodeActor::spawn(node.clone(), shutdown.child_token());

    local
        .configure(ChannelsConfig {
            min_desired_connections: 1,
            max_connections_per_address: 0,
            ..Default::default()
        })
        .expect("configure");

    local
        .add_unconnected_peers(vec!["127.0.0.2:20333".parse().expect("endpoint")])
        .expect("add unconnected peer");

    local.trigger_timer().expect("trigger timer");

    assert_eq!(
        unconnected_count(&local).await,
        0,
        "rejected connect targets should not be requeued automatically"
    );

    shutdown.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn address_book_groups_same_ip_and_uses_version_timestamp() {
    let settings = Arc::new(ProtocolSettings::default());
    let node = Arc::new(LocalNode::new(
        settings.clone(),
        10333,
        "/agent".to_string(),
    ));

    let (probe_a, _rx_a) = make_peer();
    let (probe_b, _rx_b) = make_peer();

    let mut version_a = peer_version(&settings);
    version_a.timestamp = 111;
    let mut version_b = peer_version(&settings);
    version_b.timestamp = 111;

    node.register_remote_node(
        probe_a,
        RemoteNodeSnapshot {
            remote_address: "10.0.0.11:40001".parse().expect("remote a"),
            remote_port: 40001,
            listen_tcp_port: 20333,
            last_block_index: 0,
            version: version_a.version,
            services: 0,
            timestamp: 9_999,
        },
        version_a,
    );
    node.register_remote_node(
        probe_b,
        RemoteNodeSnapshot {
            remote_address: "10.0.0.11:40002".parse().expect("remote b"),
            remote_port: 40002,
            listen_tcp_port: 30333,
            last_block_index: 0,
            version: version_b.version,
            services: 0,
            timestamp: 8_888,
        },
        version_b,
    );

    let addresses = node.address_book();
    assert_eq!(addresses.len(), 1, "Neo groups addr responses by peer IP");
    assert_eq!(addresses[0].timestamp, 111);
}

#[tokio::test]
async fn handshake_failure_does_not_requeue_outbound_endpoint() {
    let settings = Arc::new(ProtocolSettings::default());
    let node = Arc::new(LocalNode::new(
        settings.clone(),
        10333,
        "/agent".to_string(),
    ));
    let shutdown = CancellationToken::new();
    let (local, task) = LocalNodeActor::spawn(node.clone(), shutdown.child_token());

    let endpoint = "35.238.34.240:20333".parse().expect("endpoint");
    node.track_pending(endpoint);

    local
        .try_peer(PeerCommand::ConnectionFailed { endpoint })
        .expect("report handshake failure");

    assert_eq!(
        unconnected_count(&local).await,
        0,
        "failed handshakes should not be requeued immediately"
    );

    shutdown.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn connect_before_config_is_deferred_until_configure() {
    let settings = Arc::new(ProtocolSettings::default());
    let node = Arc::new(LocalNode::new(
        settings.clone(),
        10333,
        "/agent".to_string(),
    ));
    let shutdown = CancellationToken::new();
    let (local, task) = LocalNodeActor::spawn(node.clone(), shutdown.child_token());

    let endpoint = "192.0.2.1:20333".parse().expect("endpoint");
    local
        .try_peer(PeerCommand::Connect {
            endpoint,
            is_trusted: false,
        })
        .expect("connect before config");

    assert!(
        !connecting_peers(&local).await.contains(&endpoint),
        "pre-config connect should be deferred until configuration arrives"
    );

    local
        .configure(ChannelsConfig {
            min_desired_connections: 1,
            ..Default::default()
        })
        .expect("configure");

    timeout(Duration::from_millis(200), async {
        loop {
            if connecting_peers(&local).await.contains(&endpoint) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("configured local node should process the deferred connect request");

    shutdown.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn outbound_tcp_failure_does_not_requeue_endpoint() {
    let settings = Arc::new(ProtocolSettings::default());
    let node = Arc::new(LocalNode::new(
        settings.clone(),
        10333,
        "/agent".to_string(),
    ));
    let shutdown = CancellationToken::new();
    let (local, task) = LocalNodeActor::spawn(node.clone(), shutdown.child_token());

    let endpoint = "35.238.34.240:20333".parse().expect("endpoint");
    node.track_pending(endpoint);

    local
        .tell(LocalNodeCommand::OutboundTcpFailed {
            endpoint,
            is_trusted: false,
            error: "timed out".to_string(),
            timed_out: true,
            permission_denied: false,
        })
        .expect("report tcp failure");

    assert_eq!(
        unconnected_count(&local).await,
        0,
        "failed tcp dials should not be requeued immediately"
    );

    shutdown.cancel();
    let _ = task.await;
}
