//! Integration tests for [`TaskManager`](neo_system::network::p2p::TaskManager) restart behavior.

use neo_primitives::UInt256;
use neo_system::neo_system::NeoSystem;
use neo_system::network::p2p::messages::ProtocolMessage;
use neo_system::network::p2p::payloads::{InvPayload, InventoryType, VersionPayload};
use neo_system::network::p2p::{
    MessageCommand, PeerRef, RemoteNodeCommand, TaskManager, allocate_peer_id,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::mpsc;
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;

fn make_peer() -> (PeerRef, mpsc::Receiver<RemoteNodeCommand>) {
    let (tx, rx) = mpsc::channel(64);
    let (relay_tx, _relay_rx) = mpsc::channel(16);
    (PeerRef::new(allocate_peer_id(), tx, relay_tx), rx)
}

#[derive(Clone)]
struct WarnCountLayer {
    count: Arc<AtomicUsize>,
}

impl<S> Layer<S> for WarnCountLayer
where
    S: Subscriber,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        if *event.metadata().level() == Level::WARN && event.metadata().target() == "neo" {
            self.count.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn restart_tasks_from_unknown_peer_does_not_broadcast_getdata() {
    let shutdown = CancellationToken::new();
    let (task_manager, task) = TaskManager::spawn(shutdown.child_token());

    let (peer_a, mut rx_a) = make_peer();
    let (peer_b, mut rx_b) = make_peer();
    let (unknown_sender, _unknown_rx) = make_peer();

    let version = VersionPayload::default();
    task_manager
        .register_peer(peer_a, version.clone())
        .expect("register a");
    task_manager
        .register_peer(peer_b, version)
        .expect("register b");

    tokio::time::sleep(Duration::from_millis(50)).await;
    while rx_a.try_recv().is_ok() {}
    while rx_b.try_recv().is_ok() {}

    let hash = UInt256::from([9u8; 32]);
    task_manager
        .restart_tasks(
            unknown_sender,
            InvPayload::create(InventoryType::Transaction, &[hash]),
        )
        .expect("restart tasks");

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(rx_a.try_recv().is_err(), "unknown peer restarted peer a");
    assert!(rx_b.try_recv().is_err(), "unknown peer restarted peer b");

    shutdown.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn broadcast_restart_tasks_broadcasts_getdata() {
    let shutdown = CancellationToken::new();
    let (task_manager, task) = TaskManager::spawn(shutdown.child_token());

    let (peer_a, mut rx_a) = make_peer();
    task_manager
        .register_peer(peer_a, VersionPayload::default())
        .expect("register a");

    let hash = UInt256::from([10u8; 32]);
    task_manager
        .broadcast_restart_tasks(InvPayload::create(InventoryType::Transaction, &[hash]))
        .expect("restart tasks");

    let cmd = timeout(Duration::from_secs(2), rx_a.recv())
        .await
        .expect("timeout waiting for peer a")
        .expect("peer a command");
    match cmd {
        RemoteNodeCommand::Send(msg) => assert_eq!(msg.command(), MessageCommand::GetData),
        other => panic!("expected Send(GetData), got {other:?}"),
    }

    shutdown.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn new_extensible_tasks_from_registered_peer_request_getdata() {
    let neo_system = NeoSystem::new(
        neo_protocol::protocol_settings::ProtocolSettings::default(),
        None,
        None,
    )
    .expect("neo system");
    let task_manager = neo_system.task_manager_handle();

    let (peer, mut rx) = make_peer();
    let version = VersionPayload::create(
        neo_protocol::protocol_settings::ProtocolSettings::default().network,
        42,
        "/peer".to_string(),
        vec![],
    );
    task_manager
        .register_peer(peer.clone(), version)
        .expect("register peer");

    let hash = UInt256::from([0x2e_u8; 32]);
    task_manager
        .new_tasks(peer, InvPayload::create(InventoryType::Extensible, &[hash]))
        .expect("new tasks");

    let getdata = timeout(Duration::from_secs(2), async {
        loop {
            match rx.recv().await {
                Some(RemoteNodeCommand::Send(msg)) if msg.command() == MessageCommand::GetData => {
                    break MessageCommand::GetData;
                }
                Some(_) => continue,
                None => panic!("peer channel closed before getdata"),
            }
        }
    })
    .await
    .expect("timeout waiting for getdata");

    assert_eq!(getdata, MessageCommand::GetData);
    neo_system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn register_peer_requests_headers_with_default_count_sentinel() {
    let neo_system = NeoSystem::new(
        neo_protocol::protocol_settings::ProtocolSettings::default(),
        None,
        None,
    )
    .expect("neo system");
    let task_manager = neo_system.task_manager_handle();

    let (peer, mut rx) = make_peer();
    let version = VersionPayload::create(
        neo_protocol::protocol_settings::ProtocolSettings::default().network,
        77,
        "/peer".to_string(),
        vec![neo_system::network::p2p::capabilities::NodeCapability::FullNode { start_height: 5 }],
    );
    task_manager
        .register_peer(peer, version)
        .expect("register peer");

    let message = timeout(Duration::from_secs(2), async {
        loop {
            match rx.recv().await {
                Some(RemoteNodeCommand::Send(message))
                    if message.command() == MessageCommand::GetHeaders =>
                {
                    break message;
                }
                Some(_) => continue,
                None => panic!("peer channel closed before getheaders"),
            }
        }
    })
    .await
    .expect("timeout waiting for getheaders");

    match message.payload {
        ProtocolMessage::GetHeaders(payload) => assert_eq!(payload.count, -1),
        other => panic!("expected getheaders payload, got {other:?}"),
    }

    neo_system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn register_closed_peer_does_not_emit_task_manager_warnings() {
    let warning_count = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(WarnCountLayer {
        count: warning_count.clone(),
    });
    let dispatch = tracing::Dispatch::new(subscriber);
    let _guard = tracing::dispatcher::set_default(&dispatch);

    let shutdown = CancellationToken::new();
    let (task_manager, task) = TaskManager::spawn(shutdown.child_token());

    let (dead_peer, dead_rx) = make_peer();
    drop(dead_rx);

    task_manager
        .register_peer(dead_peer, VersionPayload::default())
        .expect("register dead peer");

    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(
        warning_count.load(Ordering::SeqCst),
        0,
        "registering a closed peer should be ignored without warning noise",
    );

    shutdown.cancel();
    let _ = task.await;
}
