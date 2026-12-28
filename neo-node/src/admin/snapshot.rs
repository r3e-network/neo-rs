//! Live admin snapshot construction and background status/disk polling pump.

use std::sync::Arc;
use std::time::Duration;

use neo_primitives::time_provider::unix_secs;
use neo_protocol::ProtocolSettings;
use neo_rpc_server::admin::{
    DynamicStatus, NodeSnapshot, NodeSnapshotStore, PeerInfo, PeerTable, PeerTableStore,
};
use neo_system::NeoSystem;
use tokio_util::sync::CancellationToken;

use super::AdminNodeFacts;
use super::actions::ban_infos;
use crate::config::NodeConfig;
use crate::startup::BackgroundTasks;
use crate::sync::backup::network_name;

/// How often the status pump refreshes the console snapshot.
const SNAPSHOT_POLL: Duration = Duration::from_secs(1);

/// How often the pump re-samples the storage volume figures.
const DISK_SAMPLE_EVERY_TICKS: u32 = 30;

pub(super) fn initial_snapshot(
    node_config: &NodeConfig,
    protocol_settings: &ProtocolSettings,
    system: &NeoSystem,
    storage_path: Option<&str>,
    backend_name: Option<&str>,
    facts: &AdminNodeFacts,
) -> NodeSnapshot {
    let now = unix_secs();
    NodeSnapshot {
        version: env!("CARGO_PKG_VERSION").to_string(),
        network_name: network_name(protocol_settings.network).to_string(),
        network_magic: format!("0x{:08x}", protocol_settings.network),
        started_at_unix: now,
        updated_at_unix: 0,
        block_height: 0,
        header_height: 0,
        header_lag: 0,
        peer_count: 0,
        mempool_verified: 0,
        mempool_unverified: 0,
        mempool_total: 0,
        is_syncing: false,
        fast_sync: false,
        execution_mode: format!("{:?}", system.execution_mode()),
        storage_path: storage_path.map(str::to_string),
        storage_backend: backend_name.unwrap_or("memory").to_string(),
        storage_read_only: node_config.storage.read_only.unwrap_or(false),
        rpc_enabled: node_config.rpc.enabled,
        consensus_enabled: facts.consensus_enabled,
        oracle_enabled: facts.oracle_enabled,
        state_service_enabled: facts.state_service_enabled,
        state_local_root_index: None,
        state_validated_root_index: None,
        state_lag: None,
        deferred_relay_count: None,
        privacy_enabled: facts.tee_runtime_active
            && node_config.privacy.as_ref().is_some_and(|p| p.enabled),
        tee_enabled: facts.tee_runtime_active,
        peer_lag: 0,
        disk_free_gb: None,
        disk_total_gb: None,
    }
}

/// One-second pump mirroring the metrics pump's reads into the console
/// snapshot and peer table. Independent of the health endpoint: the console
/// works even when `--health-port` is unset.
pub(super) fn spawn_status_pump(
    tasks: &BackgroundTasks,
    system: Arc<NeoSystem>,
    storage_path: Option<String>,
    store: NodeSnapshotStore,
    peers: PeerTableStore,
) {
    let shutdown = tasks.cancellation_token();
    tasks.spawn("admin status pump", async move {
        status_pump_loop(system, storage_path, store, peers, shutdown).await;
    });
}

async fn status_pump_loop(
    system: Arc<NeoSystem>,
    storage_path: Option<String>,
    store: NodeSnapshotStore,
    peers: PeerTableStore,
    shutdown: CancellationToken,
) {
    // Disk figures change far slower than the sync state; sample them on a
    // slower cadence and carry the last known values forward.
    let mut disk = (None, None);
    let mut tick: u32 = 0;
    let mut sync = crate::sync::progress::PeerSampler::new(&system);
    loop {
        tokio::select! {
            () = tokio::time::sleep(SNAPSHOT_POLL) => {}
            () = shutdown.cancelled() => break,
        }

        let sampled_at_unix = unix_secs();
        // A failed read leaves the previous observation and its age intact.
        let Some((mempool_verified, mempool_unverified)) = system
            .mempool()
            .try_lock()
            .map(|pool| (pool.verified_count(), pool.unverified_count()))
        else {
            continue;
        };
        let local_node = tokio::select! {
            result = system.local_node_state() => match result {
                Ok(node) => node,
                Err(_) => continue,
            },
            () = shutdown.cancelled() => break,
        };
        let block_height = system.current_block_index();
        let header_height = system.context().observed_header_height();
        let fast_sync = system.context().is_fast_sync_mode();
        let is_syncing = fast_sync || header_height > block_height;

        // Count, height and table must refer to the same set of peers.
        let snapshots = local_node.remote_nodes();
        let peer_count = snapshots.len();
        let banned = ban_infos(local_node.banned_entries());
        let max_peer_height = snapshots
            .iter()
            .map(|snapshot| snapshot.last_block_index)
            .max()
            .unwrap_or(0);
        let peer_lag = max_peer_height.saturating_sub(block_height);
        let progress = sync.sample_at(
            sampled_at_unix,
            block_height,
            header_height,
            max_peer_height,
            peer_count,
        );
        let table = PeerTable {
            peers: snapshots
                .into_iter()
                .map(|snapshot| PeerInfo {
                    address: snapshot.remote_address.to_string(),
                    listen_port: snapshot.listen_tcp_port,
                    version: snapshot.version,
                    services: snapshot.services,
                    last_block_index: snapshot.last_block_index,
                    last_seen_unix: snapshot.timestamp,
                })
                .collect(),
            banned,
        };

        if tick.is_multiple_of(DISK_SAMPLE_EVERY_TICKS) {
            let path = storage_path.clone();
            disk = tokio::task::spawn_blocking(move || sample_storage_disk(path.as_deref()))
                .await
                .unwrap_or((None, None));
        }
        tick = tick.wrapping_add(1);

        let (state_local_root_index, state_validated_root_index) = system
            .state_store_typed()
            .ok()
            .flatten()
            .map_or((None, None), |s| s.root_indices());
        let deferred_relay_count = system
            .get_service::<crate::deferred_relay::DeferredRelayService>()
            .ok()
            .flatten()
            .map(|svc| svc.len() as u64);

        peers.update(table).await;
        store
            .update_with_progress_at(
                DynamicStatus {
                    block_height,
                    header_height,
                    peer_count: peer_count as u32,
                    mempool_verified: mempool_verified as u32,
                    mempool_unverified: mempool_unverified as u32,
                    is_syncing,
                    fast_sync,
                    peer_lag,
                    state_local_root_index,
                    state_validated_root_index,
                    deferred_relay_count,
                    disk_free_gb: disk.0,
                    disk_total_gb: disk.1,
                },
                sampled_at_unix,
                Some(serde_json::json!(progress)),
            )
            .await;
    }
}

/// Free/total space of the volume hosting the storage path, in GiB. The same
/// sysinfo read the metrics pump performs; `None` when the path is absent or
/// no mount matches.
fn sample_storage_disk(storage_path: Option<&str>) -> (Option<f64>, Option<f64>) {
    use sysinfo::{DiskExt, System, SystemExt};

    let Some(storage_path) = storage_path else {
        return (None, None);
    };
    let storage_path = crate::ops::doctor::normalize_disk_match_path(
        &std::fs::canonicalize(storage_path)
            .unwrap_or_else(|_| std::path::PathBuf::from(storage_path)),
    );
    let mut system = System::new();
    system.refresh_disks_list();
    let Some(disk) = system
        .disks()
        .iter()
        .filter(|disk| {
            let mount = crate::ops::doctor::normalize_disk_match_path(disk.mount_point());
            storage_path.starts_with(mount)
        })
        .max_by_key(|disk| disk.mount_point().as_os_str().len())
    else {
        return (None, None);
    };
    const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;
    (
        Some(disk.available_space() as f64 / BYTES_PER_GB),
        Some(disk.total_space() as f64 / BYTES_PER_GB),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "mcp")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_headers_reach_web_agent_and_readiness_on_the_same_node() {
        use crate::cli::NodeCli;
        use crate::ops::agent::{Server, Tools};
        use crate::ops::health::{HealthState, HealthThresholds, max_header_lag, readiness};
        use crate::ops::integrations::Integrations;
        use neo_rpc_server::admin::api::{AgentAccess, AgentScope};
        use serde_json::json;
        use tokio::sync::RwLock;

        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings.clone(), None, None).unwrap();
        let node = NodeConfig::default();
        let cli = NodeCli::parse_service_args(&[]).unwrap();
        let health = Arc::new(RwLock::new(HealthState::default()));
        let server = Server::new(
            AgentAccess::new(Default::default(), &"a".repeat(32), None, None).unwrap(),
            neo_rpc_server::admin::AdminMempool::new(system.clone(), None),
            health.clone(),
            None,
            &cli,
            &node,
            false,
            Integrations::new(&cli, &node, None, false, &[], None),
        );
        let store = NodeSnapshotStore::new(initial_snapshot(
            &node,
            &settings,
            &system,
            None,
            None,
            &AdminNodeFacts::default(),
        ));
        let mut header = neo_protocol::payloads::Header::new();
        header.set_index(2);
        system.context().header_cache().reset_to_tip(Some(header));
        assert_eq!(system.ledger_context().current_height(), 0);
        assert_eq!(system.ledger_context().highest_header_index(), 0);
        let tasks = BackgroundTasks::new();
        spawn_status_pump(
            &tasks,
            system.clone(),
            None,
            store.clone(),
            PeerTableStore::new(),
        );
        crate::startup::spawn_metrics_pump(
            &tasks,
            system.clone(),
            None,
            health.clone(),
            None,
            None,
        );
        let (web, progress) = tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                let (view, progress) = store.read_with_progress().await;
                if view.updated_at_unix != 0 && health.read().await.height_sampled_at.is_some() {
                    break (
                        view,
                        progress.expect("P2P observation must accompany this height"),
                    );
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        let agent = server
            .call(AgentScope::Read, "neo_get_sync_status", json!({}))
            .await
            .unwrap();
        let mut probes = Vec::new();
        for configured in [0, 1, 2, 3] {
            let limit = HealthThresholds::with_max_header_lag(max_header_lag(Some(configured)));
            let (code, body) = readiness(&health, limit, false).await;
            probes.push((code.as_u16(), body["lag"].as_u64()));
        }
        assert!(tasks.shutdown(Duration::from_secs(5)).await);
        let snapshot = system.readiness(Some(1));
        system.shutdown().await.unwrap();
        assert_eq!(agent["header_lag"], 2);
        assert_eq!(progress["updated_at_unix"], web.updated_at_unix);
        assert_eq!(progress["kind"], "p2p");
        assert_eq!(progress["phase"], "catching_up");
        assert_eq!(progress["done"], web.block_height);
        assert_eq!(progress["total"], web.header_height);
        assert_eq!(progress["target_height"], 2);
        assert_eq!(progress["percent"], 0.0);
        assert_eq!(
            (
                web.header_height,
                web.block_height,
                web.is_syncing,
                &probes[..]
            ),
            (
                2,
                0,
                true,
                &[
                    (200, Some(2)),
                    (503, Some(2)),
                    (200, Some(2)),
                    (200, Some(2))
                ][..]
            ),
        );
        assert_eq!(
            (
                snapshot.header_height,
                snapshot.header_lag,
                snapshot.healthy
            ),
            (2, 2, false)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admin_pump_skips_busy_pool_without_stalling_and_resumes() {
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings.clone(), None, None).unwrap();
        let mut previous = initial_snapshot(
            &NodeConfig::default(),
            &settings,
            &system,
            None,
            None,
            &AdminNodeFacts::default(),
        );
        previous.updated_at_unix = 1;
        previous.mempool_verified = 42;
        let store = NodeSnapshotStore::new(previous);
        let peers = PeerTableStore::new();
        let shutdown = CancellationToken::new();

        // A separate thread releases a contended lock even if the runtime stalls.
        let pool = system.mempool();
        let (ready, held) = tokio::sync::oneshot::channel();
        let (release, unlock) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = pool.lock();
            ready.send(()).unwrap();
            unlock.recv_timeout(Duration::from_secs(2)).is_ok()
        });
        held.await.unwrap();
        let started = std::time::Instant::now();
        let pump = status_pump_loop(
            system.clone(),
            None,
            store.clone(),
            peers.clone(),
            shutdown.clone(),
        );
        tokio::pin!(pump);
        // The timer and the pump must be polled on the same worker.
        tokio::select! {
            () = &mut pump => panic!("pump stopped before the first poll"),
            () = tokio::time::sleep(SNAPSHOT_POLL + Duration::from_millis(150)) => {}
        }
        let during = store.read().await;
        let elapsed = started.elapsed();
        let _ = release.send(());
        let responsive = holder.join().unwrap();
        let wait = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let current = store.read().await;
                if current.updated_at_unix > 1 {
                    break current;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let resumed = tokio::select! {
            () = &mut pump => panic!("pump stopped before recovery"),
            result = wait => result.unwrap(),
        };
        shutdown.cancel();
        pump.await;
        system.shutdown().await.unwrap();
        eprintln!("admin first poll {elapsed:?}, responsive={responsive}");
        assert!(responsive);
        assert_eq!(during.updated_at_unix, 1);
        assert_eq!(during.mempool_verified, 42);
        assert_eq!(resumed.mempool_verified, 0);
        assert_eq!(resumed.peer_count as usize, peers.read().await.peers.len());
    }

    #[tokio::test]
    async fn cold_snapshot_has_no_dynamic_observation() {
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings.clone(), None, None).unwrap();
        let snapshot = initial_snapshot(
            &NodeConfig::default(),
            &settings,
            &system,
            None,
            None,
            &AdminNodeFacts::default(),
        );
        assert!(snapshot.started_at_unix > 0);
        assert_eq!(snapshot.updated_at_unix, 0);
        system.shutdown().await.unwrap();
    }
}
