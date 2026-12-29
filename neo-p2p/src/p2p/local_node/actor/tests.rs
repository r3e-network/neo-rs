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
async fn connected_anchor_still_discovers_explicit_loopback_seeds() {
    let settings = Arc::new(ProtocolSettings::default());
    let network = settings.network;
    let node = Arc::new(LocalNode::new(settings, 10333, "/agent".to_string()));
    let mut actor = LocalNodeActor::new(Arc::clone(&node));
    let local = |port| SocketAddr::from(([127, 0, 0, 1], port));
    actor.peer.configure(ChannelsConfig {
        tcp: Some(local(10333)),
        min_desired_connections: 6,
        max_connections_per_address: 16,
        ..Default::default()
    });

    let snapshot = RemoteNodeSnapshot {
        remote_address: local(45000),
        remote_port: 45000,
        listen_tcp_port: 10334,
        last_block_index: 10,
        version: 0,
        services: 1,
        timestamp: 100,
    };
    let (tx, mut rx) = mpsc::channel(8);
    let (relay_tx, _relay_rx) = mpsc::channel(8);
    let peer = PeerRef::new(crate::p2p::allocate_peer_id(), tx, relay_tx);
    assert!(
        actor
            .peer
            .register_connection(peer.clone(), &snapshot, false, true)
    );
    let version = VersionPayload::create(network, 0, "/node".to_string(), vec![]);
    node.register_remote_node(peer, snapshot, version);

    assert!(actor.peer.begin_connect(local(10335), false));
    actor.peer.connection_failed(local(10336));
    // The last seat must still be reachable after the first five were
    // excluded by the listener, connected, pending and retry checks.
    node.set_seed_list([
        local(10333).to_string(),
        local(10334).to_string(),
        local(45000).to_string(),
        local(10335).to_string(),
        local(10336).to_string(),
        " 127.0.0.1:10337 ".to_string(),
        "[::1]:10338".to_string(),
        "192.0.2.1:10339".to_string(),
        "localhost:10340".to_string(),
        "127.0.0.1:0".to_string(),
        local(10337).to_string(),
    ]);
    actor.need_more_peers(0).await.unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(actor.peer.unconnected_count(), 0);

    actor
        .need_more_peers(MAX_COUNT_FROM_SEED_LIST)
        .await
        .unwrap();
    assert!(matches!(
        rx.try_recv(),
        Ok(RemoteNodeCommand::Send(msg)) if msg.command() == crate::p2p::MessageCommand::GetAddr
    ));
    let mut queued = actor.peer.unconnected_peers();
    queued.sort();
    assert_eq!(queued, [local(10337), "[::1]:10338".parse().unwrap()]);
    assert_eq!(actor.peer.connecting_endpoints(), [local(10335)]);

    // One slot left in this batch. A duplicate, an advertised port or
    // a pending retry must not use it.
    actor.peer.take_connect_targets(2);
    actor.need_more_peers(1).await.unwrap();
    assert_eq!(actor.peer.unconnected_count(), 1);
    actor.need_more_peers(1).await.unwrap();
    assert_eq!(actor.peer.unconnected_count(), 2);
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

#[tokio::test]
async fn begin_tracked_connect_skips_peer_slot_when_already_pending() {
    let settings = Arc::new(ProtocolSettings::default());
    let node = Arc::new(LocalNode::new(settings, 10333, "/agent".to_string()));
    let mut actor = LocalNodeActor::new(Arc::clone(&node));
    let (tx, _rx) = mpsc::channel(1);
    let handle = LocalNodeHandle::new(tx);
    let ep: SocketAddr = "192.0.2.9:10333".parse().unwrap();

    node.track_pending(ep);
    assert!(!actor.begin_tracked_connect(&handle, ep, false));
    assert!(actor.peer.connecting_endpoints().is_empty());
}
