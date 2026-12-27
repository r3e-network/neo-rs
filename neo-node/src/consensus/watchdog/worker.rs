//! One join barrier per generation. Never launch a replacement until the old
//! actor (including any synchronous signing call) has actually returned.
use super::*;
use crate::consensus::DbftRound;
use neo_system::NeoSystem;
use std::sync::Arc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};

impl Watchdog {
    async fn check_peers(&self, system: &NeoSystem, cancel: &CancellationToken) {
        if self.min_peers == 0 || system.is_draining() {
            return;
        }
        let count = tokio::time::timeout(Duration::from_millis(500), system.peer_count())
            .await
            .ok()
            .and_then(Result::ok);
        if self.sample_peers(count, Instant::now())
            && !cancel.is_cancelled()
            && !system.is_draining()
        {
            match system.local_node_handle().rebootstrap_seeds() {
                Ok(()) => {
                    let mut state = self.state.lock();
                    state.last_action = Some("retry_peers");
                    state.peer_retries = state.peer_retries.saturating_add(1);
                }
                Err(error) => {
                    warn!(target: "neo::consensus", %error, "failed to queue seed discovery")
                }
            }
        }
    }

    pub(in crate::consensus) async fn supervise<F, Fut>(
        &self,
        system: &NeoSystem,
        round: &Mutex<DbftRound>,
        cancel: CancellationToken,
        start: F,
    ) where
        F: Fn(CancellationToken) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut restart = false;
        while !cancel.is_cancelled() && !system.is_draining() {
            self.begin(Instant::now(), restart);
            let child = cancel.child_token();
            let mut live = JoinSet::new();
            live.spawn(start(child.clone()));
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let result = loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        child.cancel();
                        break live.join_next().await;
                    }
                    done = live.join_next()=> break done,
                    _ = tick.tick() => {
                        // Shutdown owns the drain window. Leave any in-flight round to
                        // the existing producer stop sequence, with recovery disabled.
                        if system.is_draining() {continue;}
                        if self.begin_cancellation(Instant::now()) {
                            *round.lock() = DbftRound::Waiting;
                            warn!(target:"neo::consensus", "dBFT heartbeat expired, cancelling worker");
                            child.cancel();
                            match tokio::time::timeout(CANCEL_GRACE,live.join_next()).await {
                                Ok(done)=>break done,
                                Err(_) => {
                                    // A detached or still-running signer is not safe to replace.
                                    // Only a live parent can reap and replace the whole process.
                                    if !cancel.is_cancelled() && !system.is_draining() {
                                        error!(target:"neo::consensus","dBFT worker has not stopped; no replacement may sign until it exits");
                                        crate::ops::supervisor::exit_unresponsive_consensus();
                                    }
                                    break live.join_next().await;
                                }
                            }
                        }
                        self.check_peers(system, &cancel).await;
                    }
                }
            };
            *round.lock() = DbftRound::Waiting;
            if cancel.is_cancelled() || system.is_draining() {
                break;
            }
            warn!(target:"neo::consensus", panicked = matches!(result, Some(Err(ref e)) if e.is_panic()), "dBFT worker exited unexpectedly");
            if !self.enabled {
                break;
            }
            let Some(delay) = self.state.lock().backoff(Instant::now()) else {
                error!(target:"neo::consensus", "dBFT restart budget exhausted; operator intervention required");
                return;
            };
            tokio::select! {
                ()=cancel.cancelled()=>break,
                ()=tokio::time::sleep(delay)=>restart=true,
            }
        }
        self.state.lock().phase = Phase::Stopped;
    }
}
