use super::helpers::{PersistCompletedHarness, deliver, encode};
use crate::{ConsensusEvent, ConsensusService};
use std::sync::Arc;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

async fn run_node(
    mut service: ConsensusService,
    mut events: mpsc::Receiver<ConsensusEvent>,
    socket: Arc<UdpSocket>,
    peers: Vec<std::net::SocketAddr>,
    committed: mpsc::Sender<u32>,
) {
    let mut buf = vec![0u8; 65_535];
    loop {
        tokio::select! {
            event = events.recv() => {
                match event {
                    Some(ConsensusEvent::BroadcastMessage(payload)) => {
                        let bytes = encode(&payload);
                        for peer in &peers {
                            let _ = socket.send_to(&bytes, *peer).await;
                        }
                    }
                    Some(ConsensusEvent::RequestTransactions { .. }) => {
                        let _ = service.on_transactions_received(Vec::new());
                    }
                    Some(ConsensusEvent::BlockCommitted { block_index, .. }) => {
                        let _ = committed.send(block_index).await;
                        return;
                    }
                    Some(_) => {}
                    None => return,
                }
            }
            received = socket.recv_from(&mut buf) => {
                let Ok((len, _from)) = received else { continue };
                deliver(&mut service, &buf[..len]);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_validators_commit_over_real_udp_transport() {
    let network = 0x4E454F;
    let mut harness = PersistCompletedHarness::new(network, 4);
    harness
        .persist_completed_all(
            0,
            neo_primitives::UInt256::from([1u8; 32]),
            1_700_000_000_000,
        )
        .expect("start consensus");
    harness.fire_initial_timers().expect("primary proposal");
    let (mut services, mut receivers) = harness.into_parts();
    let mut sockets = Vec::new();
    let mut addresses = Vec::new();
    for _ in 0..4 {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind udp"));
        addresses.push(socket.local_addr().expect("local addr"));
        sockets.push(socket);
    }

    let (committed_tx, mut committed_rx) = mpsc::channel(8);
    for (index, socket) in sockets.iter().enumerate() {
        let peers = addresses
            .iter()
            .enumerate()
            .filter(|(peer, _)| *peer != index)
            .map(|(_, address)| *address)
            .collect();
        tokio::spawn(run_node(
            services.remove(0),
            receivers.remove(0),
            Arc::clone(socket),
            peers,
            committed_tx.clone(),
        ));
    }

    let committed = tokio::time::timeout(std::time::Duration::from_secs(10), committed_rx.recv())
        .await
        .expect("consensus timeout")
        .expect("commit event");
    assert_eq!(committed, 1);
}
