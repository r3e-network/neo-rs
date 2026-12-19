//
// actor_impl.rs - Tokio event loop implementation for LocalNodeActor
//

use super::actor::LocalNodeActor;
use super::*;

impl LocalNodeActor {
    /// Spawns the typed Tokio local-node loop and returns its handle and join handle.
    pub fn spawn(
        state: Arc<LocalNode>,
        shutdown: CancellationToken,
    ) -> (LocalNodeHandle, JoinHandle<()>) {
        let (tx, rx) = mpsc::channel(crate::p2p::runtime::P2P_MAILBOX_CAPACITY);
        let handle = LocalNodeHandle::new(tx);
        let loop_handle = handle.clone();
        let task = tokio::spawn(run_local_node(Self::new(state), rx, loop_handle, shutdown));
        (handle, task)
    }
}

async fn run_local_node(
    mut actor: LocalNodeActor,
    mut rx: mpsc::Receiver<LocalNodeMsg>,
    self_handle: LocalNodeHandle,
    shutdown: CancellationToken,
) {
    let mut timer = tokio::time::interval_at(
        tokio::time::Instant::now() + PEER_TIMER_INTERVAL,
        PEER_TIMER_INTERVAL,
    );
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if actor.stop_requested {
            break;
        }
        let outcome = tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            msg = rx.recv() => match msg {
                Some(LocalNodeMsg::Peer(cmd)) => actor.handle_peer_command(cmd, &self_handle).await,
                Some(LocalNodeMsg::Local(cmd)) => actor.handle_local_command(cmd, &self_handle).await,
                Some(LocalNodeMsg::Timer) => actor.handle_peer_timer(&self_handle).await,
                None => break,
            },
            _ = timer.tick(), if actor.peer.is_configured() => {
                actor.handle_peer_timer(&self_handle).await
            }
        };
        if let Err(error) = outcome {
            warn!(target: "neo", error = %error, "local node loop error");
        }
    }

    actor.peer.cancel_timer();
    if let Some(cancel) = actor.listener_cancellation.take() {
        cancel.cancel();
    }
    actor.stop_background_tasks().await;
}
