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
use crate::sync::backup::network_name;
use crate::config::NodeConfig;
use crate::startup::BackgroundTasks;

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
        updated_at_unix: now,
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
    loop {
        tokio::select! {
            () = tokio::time::sleep(SNAPSHOT_POLL) => {}
            () = shutdown.cancelled() => break,
        }

        let block_height = system.current_block_index();
        let header_height = system.ledger_context().highest_header_index();
        let peer_count = system.peer_count().await.unwrap_or(0);
        let (mempool_verified, mempool_unverified) = {
            // Bind the Arc before locking: the guard must not outlive the
            // temporary returned by `mempool()`.
            let pool = system.mempool();
            let pool = pool.lock();
            (pool.verified_count(), pool.unverified_count())
        };
        let fast_sync = system.context().is_fast_sync_mode();
        let is_syncing = fast_sync || header_height.saturating_sub(block_height) > 0;

        // The peer table doubles as the peer-height source: `peer_lag` is
        // derived from the same snapshots the console renders.
        let snapshots = system.remote_node_snapshots().await.unwrap_or_default();
        let banned = system
            .local_node_state()
            .await
            .map(|local_node| ban_infos(local_node.banned_entries()))
            .unwrap_or_default();
        let max_peer_height = snapshots
            .iter()
            .map(|snapshot| snapshot.last_block_index)
            .max()
            .unwrap_or(0);
        let peer_lag = max_peer_height.saturating_sub(block_height);
        peers
            .update(PeerTable {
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
            })
            .await;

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
            .map_or((None, None), |s| {
                (s.local_root_index_opt(), s.validated_root_index_opt())
            });
        let deferred_relay_count = system
            .get_service::<crate::deferred_relay::DeferredRelayService>()
            .ok()
            .flatten()
            .map(|svc| svc.len() as u64);

        store
            .update_dynamic(DynamicStatus {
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
            })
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
    let storage_path = std::fs::canonicalize(storage_path)
        .unwrap_or_else(|_| std::path::PathBuf::from(storage_path));
    let mut system = System::new();
    system.refresh_disks_list();
    let Some(disk) = system
        .disks()
        .iter()
        .filter(|disk| storage_path.starts_with(disk.mount_point()))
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
