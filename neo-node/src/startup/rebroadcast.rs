//! Periodic transaction announcements. The sampled outcome records an enqueue
//! attempt, never an acknowledgement from a peer or a transaction confirmation.

use super::tasks::{BackgroundTasks, TaskRestartPolicy};
use crate::config::NodeConfig;
use neo_p2p::p2p::payloads::InventoryType;
use neo_system::NeoSystem;
use parking_lot::Mutex;
use std::{sync::Arc, time::Duration};
use tracing::{info, warn};

const TASK: &str = "local tx rebroadcaster";
const MAX_BATCH: usize = 256;
// Match the Agent's peer observation budget for this same local actor.
const PEER_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Empty,
    PeersUnavailable,
    NoPeers,
    NoEligible,
    QueueFailed,
    Queued,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
struct Cycle {
    at_unix_ms: u64,
    result: Outcome,
    peers: Option<usize>,
    queued: usize,
}

#[derive(Debug)]
pub(crate) struct LocalRebroadcast {
    interval: Duration,
    last: Mutex<Option<Cycle>>,
    #[cfg(all(feature = "mcp", feature = "admin"))]
    // The metrics registry owns a fatal callback that retains HealthState.
    registry: std::sync::Weak<super::tasks::TaskHealthRegistry>,
}

impl LocalRebroadcast {
    pub(crate) fn from_config(
        config: &NodeConfig,
        #[cfg(all(feature = "mcp", feature = "admin"))] tasks: &BackgroundTasks,
    ) -> Option<Arc<Self>> {
        let seconds = config.mempool.as_ref()?.rebroadcast_interval_secs?;
        (seconds > 0).then(|| {
            Arc::new(Self {
                interval: Duration::from_secs(seconds),
                last: Mutex::new(None),
                #[cfg(all(feature = "mcp", feature = "admin"))]
                registry: Arc::downgrade(&tasks.health_registry()),
            })
        })
    }

    pub(crate) fn start(self: Arc<Self>, tasks: &BackgroundTasks, system: Arc<NeoSystem>) {
        info!(target: "neo", interval_secs = self.interval.as_secs(), "local transaction rebroadcaster enabled");
        tasks.spawn_supervised(TASK, TaskRestartPolicy::default(), move |shutdown, hb| {
            let system = Arc::clone(&system);
            let worker = Arc::clone(&self);
            async move {
                loop {
                    let cycle = tokio::select! {
                        biased;
                        () = shutdown.cancelled() => break,
                        cycle = async {
                            tokio::time::sleep(worker.interval).await;
                            hb.beat();
                            Self::tick(&system).await
                        } => cycle,
                    };
                    *worker.last.lock() = Some(cycle);
                }
            }
        });
    }

    async fn tick(system: &NeoSystem) -> Cycle {
        let sample = |result, peers, queued| Cycle {
            at_unix_ms: neo_primitives::time_provider::unix_millis(),
            result,
            peers,
            queued,
        };
        if system.tracked_local_tx_count() == 0 {
            return sample(Outcome::Empty, None, 0);
        }
        let peers = tokio::time::timeout(PEER_TIMEOUT, system.peer_count())
            .await
            .ok()
            .and_then(Result::ok);
        // Still prune while offline, without consuming the next batch.
        let limit = if peers.unwrap_or_default() == 0 {
            0
        } else {
            MAX_BATCH
        };
        let hashes = system.collect_pending_local_txs_for_rebroadcast(limit);
        if hashes.is_empty() {
            let result = match peers {
                None => Outcome::PeersUnavailable,
                Some(0) => Outcome::NoPeers,
                Some(_) => Outcome::NoEligible,
            };
            return sample(result, peers, 0);
        }
        let count = hashes.len();
        if let Err(err) = system
            .local_node_handle()
            .broadcast_inv(InventoryType::Transaction, hashes)
        {
            warn!(target: "neo", error = %err, count, "failed to rebroadcast locally submitted transactions");
            sample(Outcome::QueueFailed, peers, 0)
        } else {
            crate::ops::metrics::record_mempool_rebroadcast(count as u64);
            info!(target: "neo::rpc::tx_audit", count, peers, "queued pending local transaction announcements");
            sample(Outcome::Queued, peers, count)
        }
    }

    /// Project fixed fields only. Do not enumerate registrations, read the
    /// ledger, prune, or move the worker's page cursor while monitoring it.
    #[cfg(all(feature = "mcp", feature = "admin"))]
    pub(crate) fn observe(worker: Option<&Self>, system: &NeoSystem) -> serde_json::Value {
        use serde_json::json;
        let status = worker.and_then(|w| w.registry.upgrade()?.task_progress(TASK));
        json!({
            "interval_secs":worker.map_or(0, |w| w.interval.as_secs()),
            "tracked":system.tracked_local_tx_count(),
            "capacity":system.context().local_transaction_tracking_capacity(),
            "worker":status.map(|(state, restarts, last_heartbeat_ms)|
                json!({"state":state,"restarts":restarts,"last_heartbeat_ms":last_heartbeat_ms})),
            "last_cycle":worker.and_then(|w| *w.last.lock()),
        })
    }
}

#[cfg(all(test, feature = "mcp", feature = "admin"))]
mod tests {
    use super::*;
    use neo_primitives::UInt256;
    use neo_protocol::ProtocolSettings;
    use serde_json::{Value, json};

    fn worker(tasks: &BackgroundTasks) -> Arc<LocalRebroadcast> {
        let mut config = NodeConfig::default();
        config
            .mempool
            .get_or_insert_default()
            .rebroadcast_interval_secs = Some(1);
        LocalRebroadcast::from_config(&config, tasks).unwrap()
    }

    async fn wait_cycle(worker: &LocalRebroadcast, system: &NeoSystem, expected: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let value = LocalRebroadcast::observe(Some(worker), system);
                if value["last_cycle"]["result"] == expected {
                    break value;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("waiting for local announcement worker")
    }

    #[test]
    fn metrics_callback_does_not_keep_health_and_worker_alive() {
        let tasks = BackgroundTasks::new();
        let health = Arc::new(tokio::sync::RwLock::new(crate::ops::health::HealthState {
            local_rebroadcast: Some(worker(&tasks)),
            ..Default::default()
        }));
        // Match spawn_metrics_pump's ownership without starting a runtime.
        let retained = Arc::downgrade(&health);
        tasks
            .health_registry()
            .set_fatal_callback(Arc::new(move |_, _| {
                if let Ok(mut state) = health.try_write() {
                    state.fatal_error = true;
                }
            }));
        assert!(retained.upgrade().is_some());
        drop(tasks);
        assert!(retained.upgrade().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn verified_transaction_is_queued_without_claiming_peer_delivery() {
        use neo_execution::native::{
            AccountState, GasToken, NativeContract, fungible_token::PREFIX_ACCOUNT,
        };
        use neo_primitives::{VerifyResult, WitnessScope};
        use neo_protocol::payloads::{Signer, Transaction, Witness};
        use neo_storage::{StorageItem, StorageKey};
        use neo_vm::{BinarySerializer, ExecutionEngineLimits, OpCode};

        let settings = ProtocolSettings {
            network: 99_102_618,
            seed_list: Vec::new(),
            ..Default::default()
        };
        let system = NeoSystem::new(settings, None, None).unwrap();
        // Fund the one-instruction witness in memory and use normal admission.
        let witness = Witness::new_with_scripts(vec![], vec![OpCode::PUSH1.byte()]);
        let sender = witness.script_hash();
        let key = StorageKey::create_with_uint160(GasToken::new().id(), PREFIX_ACCOUNT, &sender);
        let balance = AccountState::with_balance(500_000_000i64.into());
        let bytes = BinarySerializer::serialize_stack_value(
            &balance.to_stack_value(),
            &ExecutionEngineLimits::default(),
        )
        .unwrap();
        let mut store = system.context().store_snapshot_cache();
        store
            .try_update(key, StorageItem::from_bytes(bytes))
            .unwrap();
        store.try_commit().unwrap();
        drop(store);
        let mut tx = Transaction::new();
        tx.set_signers(vec![Signer::new(sender, WitnessScope::NONE)]);
        tx.set_witnesses(vec![witness]);
        tx.set_script(vec![OpCode::PUSH1.byte()]);
        tx.set_valid_until_block(42);
        tx.set_system_fee(1);
        tx.set_network_fee(100_000_000);
        let hash = tx.hash();
        let expiry = tx.valid_until_block();
        assert_eq!(
            system.mempool().lock().try_add(
                tx,
                system.store_cache().data_cache(),
                system.settings()
            ),
            VerifyResult::Succeed
        );
        system.track_local_transaction(hash, expiry);

        // Only a peer table entry exists. No socket is opened or message acknowledged.
        let local = system.local_node_state().await.unwrap();
        local.add_peer(([127, 0, 0, 1], 12000).into(), None, 0, 0, 0);
        drop(local);
        let tasks = BackgroundTasks::new();
        let monitor = worker(&tasks);
        monitor.clone().start(&tasks, system.clone());
        let report = wait_cycle(&monitor, &system, "queued").await;
        assert_eq!(report["last_cycle"]["peers"], 1);
        assert_eq!(report["last_cycle"]["queued"], 1);
        assert_eq!(report["tracked"], 1);
        assert!(system.is_local_transaction_tracked(&hash));
        assert!(tasks.shutdown(Duration::from_secs(10)).await);
        system.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn registrations_are_independent_of_worker_and_delivery() {
        let mut settings = ProtocolSettings::default();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let tasks = BackgroundTasks::new();
        let mut config = NodeConfig::default();
        assert!(LocalRebroadcast::from_config(&config, &tasks).is_none());
        let hash = UInt256::from([7; 32]);
        system.track_local_transaction(hash, 1);
        config
            .mempool
            .get_or_insert_default()
            .rebroadcast_interval_secs = Some(0);
        assert!(LocalRebroadcast::from_config(&config, &tasks).is_none());
        let disabled = LocalRebroadcast::observe(None, &system);
        assert_eq!(disabled["interval_secs"], 0);
        assert_eq!(disabled["tracked"], 1);
        assert!(disabled["worker"].is_null() && disabled["last_cycle"].is_null());

        let monitor = worker(&tasks);
        let report = || LocalRebroadcast::observe(Some(&monitor), &system);
        assert!(report()["worker"].is_null());
        Arc::clone(&monitor).start(&tasks, Arc::clone(&system));
        let first = wait_cycle(&monitor, &system, "no_peers").await;
        assert_eq!(first["interval_secs"], 1);
        assert_eq!(first["tracked"], 1);
        assert_eq!(first["worker"]["state"], "running");
        assert_eq!(first["worker"]["restarts"], 0);
        assert!(first["worker"]["last_heartbeat_ms"].as_u64().unwrap() > 0);
        assert_eq!(first["last_cycle"]["result"], "no_peers");
        assert_eq!(first["last_cycle"]["peers"], 0);
        assert_eq!(first["last_cycle"]["queued"], 0);
        assert!(system.is_local_transaction_tracked(&hash));
        assert!(tasks.shutdown(Duration::from_secs(10)).await);
        assert_eq!(report()["worker"]["state"], "stopped");
        assert!(!first.to_string().contains(&hash.to_string()));
        assert_eq!(first["worker"].as_object().unwrap().len(), 3);
        system.untrack_local_transaction(&hash);
        let cycle = LocalRebroadcast::tick(&system).await;
        let empty = json!(cycle);
        assert_eq!(empty["result"], "empty");
        assert!(empty["peers"].is_null());
        assert_eq!(empty["queued"], 0);
        system.shutdown().await.unwrap();
    }
}
