//! Health endpoint and metrics pump setup.

use super::tasks::BackgroundTasks;
use crate::cli::NodeCli;
use crate::config::NodeConfig;
use crate::ops::health::IndexerHealth;
use crate::ops::metrics::{AccelerationSnapshot, NodeMetrics};
use neo_system::{ExecutionProfileSnapshot, NeoSystem};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sysinfo::{DiskExt, System, SystemExt};
use tokio::sync::RwLock;
use tracing::{error, info, warn};

/// Per-interval deltas of the opt-in persistence stage timings.
///
/// Stage times are wall-clock sums, so a stage can exceed the interval when
/// the measured work overlaps another stage it nests (see
/// `ExecutionProfileSnapshot`).
#[derive(Debug, PartialEq)]
pub(crate) struct PersistProfileDelta {
    pub(crate) blocks: u64,
    pub(crate) snapshot_open_ms: u64,
    pub(crate) transaction_hash_ms: u64,
    pub(crate) on_persist_ms: u64,
    pub(crate) transaction_loop_ms: u64,
    pub(crate) post_persist_ms: u64,
    pub(crate) participant_precommit_ms: u64,
    pub(crate) state_change_extraction_ms: u64,
    pub(crate) mpt_ms: u64,
    pub(crate) store_commit_ms: u64,
    pub(crate) store_change_application_ms: u64,
    pub(crate) store_write_batch_build_ms: u64,
    pub(crate) store_database_write_ms: u64,
    pub(crate) runtime_update_ms: u64,
    pub(crate) post_commit_ms: u64,
}

/// Difference between two persistence profile samples.
///
/// Returns `None` when no block was profiled between the samples or when the
/// second sample does not continue the first (profiling was toggled, which
/// restarts the sample).
pub(crate) fn persist_profile_delta(
    previous: &ExecutionProfileSnapshot,
    current: &ExecutionProfileSnapshot,
) -> Option<PersistProfileDelta> {
    let blocks = current.blocks.checked_sub(previous.blocks)?;
    if blocks == 0 {
        return None;
    }
    let millis = |stage: fn(&ExecutionProfileSnapshot) -> Duration| {
        let delta = stage(current).saturating_sub(stage(previous));
        u64::try_from(delta.as_millis()).unwrap_or(u64::MAX)
    };
    Some(PersistProfileDelta {
        blocks,
        snapshot_open_ms: millis(|profile| profile.snapshot_open),
        transaction_hash_ms: millis(|profile| profile.transaction_hash),
        on_persist_ms: millis(|profile| profile.on_persist),
        transaction_loop_ms: millis(|profile| profile.transaction_loop),
        post_persist_ms: millis(|profile| profile.post_persist),
        participant_precommit_ms: millis(|profile| profile.participant_precommit),
        state_change_extraction_ms: millis(|profile| profile.state_change_extraction),
        mpt_ms: millis(|profile| profile.mpt),
        store_commit_ms: millis(|profile| profile.store_commit),
        store_change_application_ms: millis(|profile| profile.store_change_application),
        store_write_batch_build_ms: millis(|profile| profile.store_write_batch_build),
        store_database_write_ms: millis(|profile| profile.store_database_write),
        runtime_update_ms: millis(|profile| profile.runtime_update),
        post_commit_ms: millis(|profile| profile.post_commit),
    })
}

pub(crate) fn start_health_endpoints(
    endpoints: Vec<crate::ops::listeners::HealthEndpoint>,
    tasks: &BackgroundTasks,
    cli: &NodeCli,
    node_config: &NodeConfig,
    health_state: Arc<RwLock<crate::ops::health::HealthState>>,
) {
    let thresholds = crate::ops::health::HealthThresholds::from_cli(cli);
    let rpc_enabled_for_health = node_config.rpc.enabled;

    for endpoint in endpoints {
        let Some(listener) = endpoint.listener else {
            continue;
        };
        let bind = endpoint.address;
        if !bind.ip().is_loopback() {
            // The routes are unauthenticated and expose chain activity metrics.
            warn!(
                target: "neo",
                %bind,
                endpoint = endpoint.id,
                "health and metrics endpoint accepts connections from other hosts; prefer 127.0.0.1"
            );
        }

        let health_state = health_state.clone();
        let shutdown = tasks.cancellation_token();
        tasks.spawn("health endpoint", async move {
            if let Err(e) = crate::ops::health::serve_health_with_thresholds(
                listener,
                thresholds,
                rpc_enabled_for_health,
                health_state,
                async move {
                    shutdown.cancelled().await;
                },
            )
            .await
            {
                error!(target: "neo", error = %e, "health endpoint failed");
            }
        });
    }
}

/// GetRemoteNodes and PeerCount read the same connected-peer table. Keep a
/// failed observation distinct from a successful empty table so we can retry
/// only the count at the original point in the metrics pump.
async fn sample_peer_height_and_count(system: &NeoSystem) -> (u32, Option<usize>) {
    let Ok(peers) = system.remote_node_snapshots().await else {
        return (0, None);
    };
    let count = peers.len();
    let height = peers
        .into_iter()
        .map(|peer| peer.last_block_index)
        .max()
        .unwrap_or(0);
    (height, Some(count))
}

fn sample_indexers(system: &NeoSystem) -> (Option<IndexerHealth>, Option<IndexerHealth>) {
    let logs = system
        .get_service::<neo_rpc_server::application_logs::ApplicationLogsService>()
        .ok()
        .flatten()
        .map(|svc| IndexerHealth {
            disabled: svc.is_disabled(),
            indexed_height: svc.last_indexed_height(),
            error_count: svc.error_count(),
        });
    let tokens = system
        .get_service::<neo_rpc_server::tokens_tracker::TokensTrackerService>()
        .ok()
        .flatten()
        .map(|svc| IndexerHealth {
            disabled: svc.is_disabled(),
            indexed_height: svc.last_indexed_height(),
            error_count: svc.error_count(),
        });
    (logs, tokens)
}

fn finish_role_sample(
    monitor: &crate::ops::role::RoleMonitor,
    result: Result<(), tokio::task::JoinError>,
) {
    // The pump has already published a fresh height. A cancelled or panicking
    // blocking worker must not attach an old ready role to that sample.
    if let Err(error) = result {
        monitor.unavailable();
        tracing::warn!(target: "neo::role", %error, "role observation failed");
    }
}

/// A devnet can commit almost as fast as the supervisor polls. If the
/// periodic sampler sleeps across a commit, the previous role immediately
/// expires and the supervisor can miss every advance. Wake on persistence
/// only for managed members. Always sample from the ledger, never the event.
async fn wait_for_height_sample(system: &NeoSystem, member_height: Option<u32>) {
    let tick = crate::ops::health::HEIGHT_SAMPLE_INTERVAL;
    let Some(previous) = member_height else {
        tokio::time::sleep(tick).await;
        return;
    };
    // Subscribe before reading the tip to cover a commit during the slow
    // part of the last sample. One wake is enough even after a batch or lag.
    let mut commits = system.event_bus().subscribe_persist_completed();
    if system.current_block_index() == previous {
        tokio::select! {
            () = tokio::time::sleep(tick) => return,
            _ = commits.recv() => {}
        }
    }
    drop(commits);
    // Coalesce a burst and let dBFT enter the new round. The normal role
    // and tip checks still reject a stale or unavailable signer.
    tokio::time::sleep(Duration::from_millis(50)).await;
}

pub(crate) fn spawn_metrics_pump(
    tasks: &BackgroundTasks,
    system: Arc<NeoSystem>,
    storage_path: Option<String>,
    health_state: Arc<RwLock<crate::ops::health::HealthState>>,
    crash_height_atomic: Option<Arc<std::sync::atomic::AtomicU32>>,
    crash_fatal_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
) {
    if let Some(ref crash_height) = crash_height_atomic {
        crash_height.store(
            system.current_block_index(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    let fatal_health_state = Arc::clone(&health_state);
    let fatal_handle = tokio::runtime::Handle::current();
    tasks
        .health_registry()
        .set_fatal_callback(Arc::new(move |task_name, reason| {
            tracing::error!(
                target: "neo",
                task = task_name,
                reason,
                "critical supervised task tripped circuit breaker; marking node fatal_error"
            );
            let state = Arc::clone(&fatal_health_state);
            fatal_handle.spawn(async move {
                state.write().await.fatal_error = true;
            });
        }));

    tasks.spawn_supervised(
        "metrics pump",
        crate::startup::tasks::TaskRestartPolicy {
            critical: true,
            ..crate::startup::tasks::TaskRestartPolicy::default()
        },
        move |shutdown, hb| {
            let metrics_storage_path = storage_path.clone();
            let metrics_system = Arc::clone(&system);
            let sync_progress = crate::sync::progress::SyncProgress::of(&system);
            let pump_health_state = Arc::clone(&health_state);
            let pump_crash_height = crash_height_atomic.clone();
            let pump_crash_fatal = crash_fatal_flag.clone();
            async move {
                if let Some(ref crash_height) = pump_crash_height {
                    crash_height.store(
                        metrics_system.current_block_index(),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                const FAST_SYNC_ENABLE_LAG: u32 = 5_000;
                const FAST_SYNC_DISABLE_LAG: u32 = 500;
                let mut fast_sync_enabled = metrics_system.context().is_fast_sync_mode();
                let mut previous_profile: Option<ExecutionProfileSnapshot> = None;
                let mut profile_reported_at = Instant::now();
                const STORAGE_METRICS_SAMPLE_INTERVAL: Duration = Duration::from_secs(30);
                let canonical_storage_path = metrics_storage_path.as_deref().map(|path| {
                    std::fs::canonicalize(path).unwrap_or_else(|_| std::path::PathBuf::from(path))
                });
                let disk_system = std::sync::Arc::new(parking_lot::Mutex::new(System::new()));
                let mut last_storage_sample: Option<Instant> = None;
                let mut last_block_time: Option<(u32, u64)> = None;
                let (role, devnet_member) = {
                    let state = pump_health_state.read().await;
                    (state.role.clone(), state.devnet_member)
                };
                let mut member_height = devnet_member.then(|| metrics_system.current_block_index());
                let indexed_role = role.as_deref().filter(|m| m.requires_current_indexes());
                #[cfg(test)]
                let barrier = metrics_system.get_service::<tests::PumpBarrier>().unwrap();
                loop {
                    tokio::select! {
                        () = wait_for_height_sample(&metrics_system, member_height) => {}
                        () = shutdown.cancelled() => break,
                    }
                    hb.beat();

                    let sampled_at = Instant::now();
                    let block_height = metrics_system.current_block_index();
                    member_height = devnet_member.then_some(block_height);
                    if let Some(ref crash_height) = pump_crash_height {
                        crash_height.store(block_height, std::sync::atomic::Ordering::Relaxed);
                    }
                    let ledger = metrics_system.ledger_context();
                    let ledger_header = ledger.highest_header_index();
                    let ledger_lag = ledger_header.saturating_sub(block_height);
                    let header_height = metrics_system.context().observed_header_height();
                    let header_lag = header_height.saturating_sub(block_height);
                    // Publish H together with H's timestamp. A newly committed
                    // header is normally still resident. If unavailable, keep
                    // the timestamp unknown until the store confirms it below.
                    if last_block_time.is_none_or(|(h, _)| h != block_height) {
                        last_block_time = ledger
                            .headers_from_index(block_height, 1)
                            .first()
                            .filter(|header| header.index() == block_height)
                            .map(|header| (block_height, header.timestamp()));
                    }
                    // These roles require both cursors to equal the observed
                    // tip. Resolve services outside the publication lock.
                    let early_indexes = indexed_role.map(|_| sample_indexers(&metrics_system));
                    let sampled_fast_sync = metrics_system.context().is_fast_sync_mode();
                    // Publish the current pool observation with this same timestamp.
                    // A contended lock must not carry an old count into a new sample.
                    let mempool = metrics_system.mempool().try_lock().map(|pool| {
                        crate::ops::health::MempoolSample {
                            verified: pool.verified_count(),
                            unverified: pool.unverified_count(),
                            capacity: pool.capacity,
                        }
                    });
                    // Publish the height pair and its observation time together. Peer queries,
                    // disk monitoring and mempool contention must not refresh an old sample.
                    {
                        let mut state = pump_health_state.write().await;
                        state.current_height = block_height;
                        state.block_height = block_height;
                        state.header_height = header_height;
                        state.height_sampled_at = Some(sampled_at);
                        state.latest_block_time_ms = last_block_time.map(|(_, ts)| ts);
                        state.is_syncing = sampled_fast_sync || header_lag > 0;
                        if let (Some(monitor), Some((logs, tokens))) = (indexed_role, early_indexes)
                        {
                            state.application_logs = logs;
                            state.tokens_tracker = tokens;
                            monitor.update_indexes(block_height, sampled_fast_sync, logs, tokens);
                        }
                        if state.devnet_member {
                            state.mempool_sample = mempool;
                        }
                        if pump_crash_fatal
                            .as_ref()
                            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                        {
                            state.fatal_error = true;
                        }
                    }
                    #[cfg(test)]
                    if let Some(gate) = &barrier {
                        gate.pause().await;
                    }
                    let (max_peer_height, sampled_count) =
                        sample_peer_height_and_count(&metrics_system).await;
                    sync_progress.peers(
                        block_height,
                        header_height.max(ledger_header),
                        max_peer_height,
                        sampled_count,
                    );
                    let peer_lag = max_peer_height.saturating_sub(block_height);
                    // External readiness also observes buffered headers. Keep
                    // catch-up mode and storage tuning on their existing
                    // ledger/peer thresholds, independent of that display.
                    let effective_sync_lag = ledger_lag.max(peer_lag);
                    let should_enable_fast_sync = if fast_sync_enabled {
                        effective_sync_lag > FAST_SYNC_DISABLE_LAG
                    } else {
                        effective_sync_lag > FAST_SYNC_ENABLE_LAG
                    };
                    if should_enable_fast_sync != fast_sync_enabled {
                        if should_enable_fast_sync {
                            // Withdraw readiness before switching modes. Only the
                            // next complete sample can restore it after catch-up.
                            if let Some(monitor) = indexed_role {
                                let mut state = pump_health_state.write().await;
                                state.is_syncing = true;
                                monitor.update_indexes(
                                    state.current_height,
                                    true,
                                    state.application_logs,
                                    state.tokens_tracker,
                                );
                            }
                            metrics_system.context().enable_fast_sync_mode();
                            // The store keeps its WAL: a catch-up may be interrupted at
                            // any moment, and the blocks already persisted must survive.
                            metrics_system.store().enable_catch_up_mode();
                            if let Ok(Some(logs)) = metrics_system
                        .get_service::<neo_rpc_server::application_logs::ApplicationLogsService>(
                    ) {
                        logs.store().enable_catch_up_mode();
                    }
                            if let Ok(Some(tracker)) = metrics_system
                        .get_service::<neo_rpc_server::tokens_tracker::TokensTrackerService>(
                    ) {
                        tracker.store().enable_catch_up_mode();
                    }
                            info!(
                                target: "neo",
                                header_lag,
                                peer_lag,
                                max_peer_height,
                                "fast sync mode enabled"
                            );
                        } else {
                            metrics_system.context().disable_fast_sync_mode();
                            if let Some(handlers) = metrics_system.state_commit_handlers() {
                                let _ = handlers.sync_flat_history();
                            }
                            metrics_system.store().disable_catch_up_mode();
                            if let Ok(Some(logs)) = metrics_system
                        .get_service::<neo_rpc_server::application_logs::ApplicationLogsService>(
                    ) {
                        logs.store().disable_catch_up_mode();
                    }
                            if let Ok(Some(tracker)) = metrics_system
                        .get_service::<neo_rpc_server::tokens_tracker::TokensTrackerService>(
                    ) {
                        tracker.store().disable_catch_up_mode();
                    }
                            info!(
                                target: "neo",
                                header_lag,
                                peer_lag,
                                max_peer_height,
                                "fast sync mode disabled"
                            );
                        }
                        fast_sync_enabled = should_enable_fast_sync;
                    }

                    let peer_count = match sampled_count {
                        Some(count) => count,
                        None => metrics_system.peer_count().await.unwrap_or(0),
                    };
                    let mempool_counts = mempool.map(|pool| (pool.verified, pool.unverified));

                    // Ingest the real P2P timeout counters instead of dropping the
                    // snapshot that was previously computed and discarded.
                    let timeouts = neo_p2p::p2p::timeouts::stats();
                    crate::ops::metrics::update_timeout_metrics(
                        peer_count,
                        timeouts.handshake + timeouts.read + timeouts.write,
                    );

                    let sample_due = last_storage_sample.is_none_or(|sampled_at| {
                        sampled_at.elapsed() >= STORAGE_METRICS_SAMPLE_INTERVAL
                    });
                    if sample_due && let Some(storage_path) = canonical_storage_path.clone() {
                        let system = std::sync::Arc::clone(&disk_system);
                        if let Ok(Some((available, total))) =
                            tokio::task::spawn_blocking(move || {
                                let target =
                                    crate::ops::doctor::normalize_disk_match_path(&storage_path);
                                let mut sys = system.lock();
                                sys.refresh_disks_list();
                                sys.disks()
                                    .iter()
                                    .filter(|disk| {
                                        target.starts_with(
                                            crate::ops::doctor::normalize_disk_match_path(
                                                disk.mount_point(),
                                            ),
                                        )
                                    })
                                    .max_by_key(|disk| {
                                        crate::ops::doctor::normalize_disk_match_path(
                                            disk.mount_point(),
                                        )
                                        .as_os_str()
                                        .len()
                                    })
                                    .map(|disk| (disk.available_space(), disk.total_space()))
                            })
                            .await
                        {
                            crate::ops::metrics::update_storage_metrics(available, total);
                        }
                        if let Some(mdbx_stats) = metrics_system.store().mdbx_stats() {
                            crate::ops::metrics::update_mdbx_metrics(&mdbx_stats);
                        }
                    }
                    // In-memory nodes also track submissions with rebroadcasting disabled.
                    if sample_due {
                        if metrics_system.tracked_local_tx_count() > 0 {
                            let prune_sys = Arc::clone(&metrics_system);
                            let _ = tokio::task::spawn_blocking(move || {
                                prune_sys.prune_tracked_local_transactions();
                            })
                            .await;
                        }
                        last_storage_sample = Some(Instant::now());
                    }

                    // Acceleration telemetry: fast-path counters, the store's read
                    // cache and write buffer, the state-root node cache, and the
                    // opt-in MPT timings. Every value below is read from a counter the
                    // execution or persistence layer already maintains; a component
                    // that is not running reports zero with its `*_enabled` gauge at
                    // zero instead of a fabricated number.
                    crate::ops::metrics::update_acceleration_metrics(
                        collect_acceleration_snapshot(&metrics_system),
                    );

                    // Enabled with `[execution] profiling`: where the persisting
                    // thread spent the last ~5 seconds. Intermediate 1s ticks preserve
                    // the baseline until the 5s window elapses.
                    let profile = metrics_system.execution_stats().profile_snapshot();
                    if let Some((interval, delta)) = sample_persist_profile_delta(
                        &mut previous_profile,
                        &mut profile_reported_at,
                        &profile,
                        Instant::now(),
                    ) {
                        info!(
                            target: "neo",
                            height = block_height,
                            interval_ms = interval.as_millis() as u64,
                            blocks = delta.blocks,
                            snapshot_open_ms = delta.snapshot_open_ms,
                            hash_ms = delta.transaction_hash_ms,
                            on_persist_ms = delta.on_persist_ms,
                            tx_loop_ms = delta.transaction_loop_ms,
                            post_persist_ms = delta.post_persist_ms,
                            precommit_ms = delta.participant_precommit_ms,
                            change_extraction_ms = delta.state_change_extraction_ms,
                            mpt_ms = delta.mpt_ms,
                            store_commit_ms = delta.store_commit_ms,
                            change_application_ms = delta.store_change_application_ms,
                            batch_build_ms = delta.store_write_batch_build_ms,
                            db_write_ms = delta.store_database_write_ms,
                            runtime_update_ms = delta.runtime_update_ms,
                            post_commit_ms = delta.post_commit_ms,
                            "block persist profile"
                        );
                    }

                    // Honest metrics: every reported value is backed by a real data
                    // source. No verified-height tracker exists in this build, so the
                    // `neo_verified_height` gauge stays at its not-collected initial
                    // value instead of echoing `block_height`, which would fabricate
                    // full verification at the chain tip.
                    const VERIFIED_HEIGHT_NOT_COLLECTED: u32 = 0;
                    let (state_local_root_index, state_validated_root_index) = metrics_system
                        .state_store_typed()
                        .ok()
                        .flatten()
                        .map_or((None, None), |s| {
                            let (local, validated) = s.root_indices();
                            (local.map(u64::from), validated.map(u64::from))
                        });
                    let deferred_relay_pending = metrics_system
                        .get_service::<crate::deferred_relay::DeferredRelayService>()
                        .ok()
                        .flatten()
                        .map(|svc| svc.len() as u64);
                    let (app_logs_health, tokens_tracker_health) =
                        early_indexes.unwrap_or_else(|| sample_indexers(&metrics_system));
                    if early_indexes.is_none()
                        && let Some(monitor) = &role
                    {
                        let system = Arc::clone(&metrics_system);
                        let worker = Arc::clone(monitor);
                        let result = tokio::task::spawn_blocking(move || {
                            worker.update(&system, app_logs_health, tokens_tracker_health);
                        })
                        .await;
                        finish_role_sample(monitor, result);
                    }
                    crate::ops::metrics::update_node_metrics(NodeMetrics {
                        block_height,
                        header_height,
                        verified_height: VERIFIED_HEIGHT_NOT_COLLECTED,
                        mempool_counts,
                        connection_count: peer_count,
                        local_root_index: state_local_root_index,
                        validated_root_index: state_validated_root_index,
                        deferred_pending: deferred_relay_pending,
                        application_logs_height: app_logs_health
                            .and_then(|h| h.indexed_height.map(u64::from)),
                        application_logs_errors: app_logs_health.map(|h| h.error_count),
                        tokens_tracker_height: tokens_tracker_health
                            .and_then(|h| h.indexed_height.map(u64::from)),
                        tokens_tracker_errors: tokens_tracker_health.map(|h| h.error_count),
                        tracked_local_txs: metrics_system.tracked_local_tx_count() as u64,
                        admission_witness_timeouts: metrics_system
                            .context()
                            .witness_timeouts_total(),
                        witness_bans: metrics_system
                            .tx_firewall()
                            .witness_ban_metrics(neo_primitives::time_provider::unix_millis()),
                    });

                    if last_block_time.is_none() {
                        let ts_sys = Arc::clone(&metrics_system);
                        if let Ok(Some(ts)) = tokio::task::spawn_blocking(move || {
                            let snap = ts_sys.try_read_snapshot().ok()?;
                            let ledger = neo_execution::native::LedgerContract::new();
                            let hash =
                                ledger.get_block_hash_by_index(&snap, block_height).ok()??;
                            let trimmed = ledger.get_trimmed_block(&snap, &hash).ok()??;
                            (trimmed.header.index() == block_height)
                                .then(|| trimmed.header.timestamp())
                        })
                        .await
                        {
                            last_block_time = Some((block_height, ts));
                        }
                    }

                    let is_syncing = metrics_system.context().is_fast_sync_mode() || header_lag > 0;
                    {
                        let mut state = pump_health_state.write().await;
                        state.peer_count = peer_count as u32;
                        state.latest_block_time_ms = last_block_time.map(|(_, ts)| ts);
                        state.state_root_validated_index =
                            state_validated_root_index.and_then(|v| u32::try_from(v).ok());
                        if let Some((verified, unverified)) = mempool_counts {
                            state.mempool_size = (verified + unverified) as u32;
                        }
                        state.is_syncing = is_syncing;
                        if early_indexes.is_none() {
                            state.application_logs = app_logs_health;
                            state.tokens_tracker = tokens_tracker_health;
                        }
                    }
                    #[cfg(test)]
                    if let Some(gate) = &barrier {
                        gate.pause().await;
                    }
                }
            }
        },
    );
}

/// Maps the running system's acceleration statistics into the metrics shape.
///
/// Every field comes from a counter that the execution or persistence layer
/// already maintains:
///
/// - fast-path outcome counters from [`NeoSystem::execution_stats`]
/// - the selected [`NeoSystem::execution_mode`]
/// - write buffer snapshots from the store's `Store::acceleration_stats` port
/// - state-root node cache and warm-root retention from the state service
/// - block-level native `OnPersist`/`PostPersist` and MPT stage timings from
///   the same persistence profile
///
/// Nothing here is derived by inference: a component that is not registered
/// answers `None`, which the exposition reports as zero. Reading the snapshots
/// takes only atomics and short locks, so this can never influence execution
/// or consensus.
fn collect_acceleration_snapshot(system: &NeoSystem) -> AccelerationSnapshot {
    let stats = system.execution_stats();
    let profile = stats.profile_snapshot();
    let acceleration = system.store().acceleration_stats();
    let state_root_node_cache = system
        .state_commit_handlers()
        .map(|handlers| handlers.node_cache_stats());

    AccelerationSnapshot::capture(
        stats.fast_path_snapshot(),
        stats.parallel_snapshot(),
        system.execution_mode(),
        &profile,
        acceleration.as_ref(),
        state_root_node_cache,
    )
}

pub(crate) fn sample_persist_profile_delta(
    previous_profile: &mut Option<ExecutionProfileSnapshot>,
    profile_reported_at: &mut Instant,
    profile: &ExecutionProfileSnapshot,
    now: Instant,
) -> Option<(Duration, PersistProfileDelta)> {
    const PROFILE_REPORT_INTERVAL: Duration = Duration::from_secs(5);
    if !profile.enabled {
        *previous_profile = None;
        return None;
    }
    let Some(previous) = previous_profile.as_ref() else {
        *previous_profile = Some(profile.clone());
        *profile_reported_at = now;
        return None;
    };
    let interval = now.duration_since(*profile_reported_at);
    if interval < PROFILE_REPORT_INTERVAL {
        return None;
    }
    let delta = persist_profile_delta(previous, profile);
    *previous_profile = Some(profile.clone());
    *profile_reported_at = now;
    delta.map(|delta| (interval, delta))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_protocol::ProtocolSettings;
    use std::time::Duration;

    // Each private test system can pause its own pump immediately before
    // peer sampling and again when the slow part of the tick has finished.
    pub(super) struct PumpBarrier(tokio::sync::Barrier);

    impl PumpBarrier {
        pub(super) async fn pause(&self) {
            self.0.wait().await;
            self.0.wait().await;
        }
    }

    fn announce_tip(system: &NeoSystem, height: u32) {
        use neo_execution::ledger::PersistCompleted;

        let mut block = (*system.genesis_block()).clone();
        block.header.set_index(height);
        system.ledger_context().record_tip(height);
        system
            .event_bus()
            .publish_persist_completed(PersistCompleted {
                block: Arc::new(block),
            });
    }

    #[tokio::test(start_paused = true)]
    async fn ordinary_and_idle_nodes_keep_the_periodic_health_sample() {
        use crate::ops::health::HEIGHT_SAMPLE_INTERVAL;

        let mut settings = ProtocolSettings::default();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let start = tokio::time::Instant::now();
        tokio::join!(wait_for_height_sample(&system, None), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            announce_tip(&system, 1);
        });
        assert_eq!(start.elapsed(), HEIGHT_SAMPLE_INTERVAL);
        let idle = tokio::time::Instant::now();
        wait_for_height_sample(&system, Some(1)).await;
        assert_eq!(idle.elapsed(), HEIGHT_SAMPLE_INTERVAL);
        system.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn devnet_commit_refreshes_the_member_before_the_next_supervisor_tick() {
        use crate::ops::health::{HEIGHT_SAMPLE_INTERVAL, HealthState};

        let mut settings = ProtocolSettings::default();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let gate = Arc::new(PumpBarrier(tokio::sync::Barrier::new(2)));
        system.add_service::<PumpBarrier, _>(gate.clone()).unwrap();
        let tasks = BackgroundTasks::new();
        let state = Arc::new(RwLock::new(HealthState {
            devnet_member: true,
            ..HealthState::default()
        }));
        spawn_metrics_pump(&tasks, system.clone(), None, state.clone(), None, None);
        gate.0.wait().await;
        gate.pause().await;
        assert_eq!(state.read().await.current_height, 0);

        // Let the periodic sampler go back to sleep, then commit a new tip.
        gate.0.wait().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let committed = tokio::time::Instant::now();
        announce_tip(&system, 1);
        gate.0.wait().await;
        let latency = committed.elapsed();
        let observed = state.read().await.current_height;
        // A tip advancing while the pump is finishing must not lose the wakeup.
        system.ledger_context().record_tip(2);
        gate.pause().await;
        gate.0.wait().await;
        let pending = tokio::time::Instant::now();
        gate.0.wait().await;
        let catch_up = pending.elapsed();
        let newest = state.read().await.current_height;
        gate.pause().await;
        gate.0.wait().await;
        assert!(tasks.shutdown(Duration::from_secs(5)).await);
        system.shutdown().await.unwrap();
        assert_eq!((observed, newest), (1, 2));
        assert!(latency < HEIGHT_SAMPLE_INTERVAL / 2, "{latency:?}");
        assert!(catch_up < HEIGHT_SAMPLE_INTERVAL / 2, "{catch_up:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn new_height_never_inherits_timestamp_of_previous_block() {
        use crate::ops::health::{HealthState, HealthThresholds, readiness};
        let mut settings = ProtocolSettings::default();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let gate = Arc::new(PumpBarrier(tokio::sync::Barrier::new(2)));
        system.add_service::<PumpBarrier, _>(gate.clone()).unwrap();
        let tasks = BackgroundTasks::new();
        let state = Arc::new(RwLock::new(HealthState::default()));
        let limit = HealthThresholds {
            max_block_age_secs: u64::MAX,
            ..HealthThresholds::with_max_header_lag(u32::MAX)
        };
        // A buffered header alone must not switch the stores to catch-up
        // mode. The same cache can retain an older header after hydration.
        let mut future = neo_protocol::payloads::Header::new();
        future.set_index(6_000);
        system.context().header_cache().reset_to_tip(Some(future));
        use crate::sync::progress::{Phase, SyncProgress};
        let progress = SyncProgress::recording();
        system
            .add_service::<SyncProgress, _>(progress.clone())
            .unwrap();
        spawn_metrics_pump(&tasks, system.clone(), None, state.clone(), None, None);
        gate.0.wait().await;
        gate.pause().await;
        let catching = progress.snapshot().unwrap();
        assert_eq!(catching.phase, Phase::CatchingUp);
        assert_eq!((catching.done, catching.total), (0, Some(6_000)));
        let original = readiness(&state, limit, false).await;
        let switched = system.context().is_fast_sync_mode();
        let genesis_time = system.genesis_block().header.timestamp();
        system
            .context()
            .header_cache()
            .reset_to_tip(Some(system.genesis_block().header.clone()));
        // Advance the cursor without a matching stored block. Neither a slow
        // read nor a missing block may pair H+1 with the time observed at H.
        system.ledger_context().record_tip(1);
        gate.pause().await;
        let early = readiness(&state, limit, false).await;
        gate.pause().await;
        let late = readiness(&state, limit, false).await;
        let waiting = progress.snapshot().unwrap();
        assert_eq!(waiting.phase, Phase::Connecting);
        assert_eq!((waiting.done, waiting.total), (1, None));
        gate.0.wait().await;
        assert!(tasks.shutdown(Duration::from_secs(5)).await);
        system.shutdown().await.unwrap();
        assert_eq!(original.0, 200);
        assert_eq!(original.1["lag"], 6_000);
        assert!(!switched);
        assert_eq!(original.1["latest_block_time_ms"], genesis_time);
        for (status, report) in [early, late] {
            assert_eq!(report["current_height"], 1);
            assert_eq!(report["header_height"], 1);
            assert_eq!(report["lag"], 0);
            assert!(report["latest_block_time_ms"].is_null(), "{report}");
            assert!(report["block_age_secs"].is_null());
            assert_eq!(status, 503);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn indexed_roles_publish_one_sample_before_waiting_for_peers() {
        use crate::config::NodeRole;
        use crate::ops::health::{HealthState, probe_readiness};
        use crate::ops::role::RoleMonitor;
        use neo_primitives::UInt256;
        use neo_rpc_server::application_logs::{ApplicationLogsService, ApplicationLogsSettings};
        use neo_rpc_server::tokens_tracker::{TokensTrackerService, TokensTrackerSettings};
        use neo_storage::persistence::providers::MemoryStore;
        use std::net::{Ipv4Addr, SocketAddr};

        async fn check(role: NodeRole) {
            let mut settings = ProtocolSettings::default();
            settings.seed_list.clear();
            let system = NeoSystem::new(settings, None, None).unwrap();
            let config = NodeConfig {
                role: Some(role),
                ..Default::default()
            };
            let monitor = RoleMonitor::install(&system, &config).unwrap().unwrap();
            let logs = Arc::new(ApplicationLogsService::new(
                ApplicationLogsSettings {
                    enabled: true,
                    ..Default::default()
                },
                Arc::new(MemoryStore::new()),
            ));
            let tokens = Arc::new(TokensTrackerService::new(
                TokensTrackerSettings {
                    enabled_trackers: vec!["NEP-17".into()],
                    ..Default::default()
                },
                Arc::new(MemoryStore::new()),
            ));
            system
                .add_service::<ApplicationLogsService, _>(logs.clone())
                .unwrap();
            system
                .add_service::<TokensTrackerService, _>(tokens.clone())
                .unwrap();
            let advance = |height| {
                let hash = UInt256::from([height as u8; 32]);
                logs.commit_external_batch(vec![(vec![0x40], b"{}".to_vec())], (height, hash))
                    .unwrap();
                tokens
                    .write_verified_cutoff_balances_with_tip(&[], &[], height, Some(hash))
                    .unwrap();
                system.ledger_context().record_tip(height);
            };
            advance(1);
            let gate = Arc::new(PumpBarrier(tokio::sync::Barrier::new(2)));
            system.add_service::<PumpBarrier, _>(gate.clone()).unwrap();
            let tasks = BackgroundTasks::new();
            let state = Arc::new(RwLock::new(HealthState {
                role: Some(monitor.clone()),
                ..Default::default()
            }));
            // No health listener. The console still reads the shared monitor.
            spawn_metrics_pump(&tasks, system.clone(), None, state.clone(), None, None);
            gate.0.wait().await;
            assert_eq!(probe_readiness(&state).await, 200, "{role:?}");
            assert_eq!(monitor.status().observed_height, Some(1));
            advance(2);
            let expired = Instant::now() - Duration::from_secs(20);
            state.write().await.height_sampled_at = Some(expired);
            gate.pause().await;
            // Late work must neither mix H+1 into H nor freshen H.
            assert_eq!(state.read().await.height_sampled_at, Some(expired));
            assert_eq!(monitor.status().observed_height, Some(1));
            assert_eq!(probe_readiness(&state).await, 503);
            gate.pause().await;
            assert_eq!(probe_readiness(&state).await, 200);
            assert_eq!(monitor.status().observed_height, Some(2));
            let sampled_at = state.read().await.height_sampled_at;

            let local = system.local_node_state().await.unwrap();
            let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, 12000));
            local.add_peer(peer, None, 0, 0, 6_000);
            gate.pause().await;
            assert!(system.context().is_fast_sync_mode());
            assert_eq!(state.read().await.height_sampled_at, sampled_at);
            assert_eq!(probe_readiness(&state).await, 503);
            assert!(local.remove_peer(&peer));
            system.ledger_context().record_tip(3);
            gate.pause().await;
            assert_eq!(probe_readiness(&state).await, 503);
            gate.pause().await;
            assert!(!system.context().is_fast_sync_mode());
            assert_eq!(probe_readiness(&state).await, 503);
            advance(3);
            gate.pause().await;
            assert_eq!(probe_readiness(&state).await, 200);
            assert_eq!(monitor.status().observed_height, Some(3));
            gate.pause().await;
            gate.0.wait().await;
            assert!(tasks.shutdown(Duration::from_secs(5)).await);
            system.shutdown().await.unwrap();
        }

        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(check(NodeRole::Exchange), check(NodeRole::Archive));
        })
        .await
        .expect("both pumps complete all phases");
    }

    #[test]
    fn persist_profile_delta_reports_only_the_blocks_between_two_samples() {
        let previous = ExecutionProfileSnapshot {
            enabled: true,
            blocks: 10,
            store_commit: Duration::from_millis(20),
            on_persist: Duration::from_millis(5),
            ..ExecutionProfileSnapshot::default()
        };
        let current = ExecutionProfileSnapshot {
            enabled: true,
            blocks: 35,
            store_commit: Duration::from_millis(70),
            on_persist: Duration::from_millis(17),
            mpt: Duration::from_millis(3),
            ..ExecutionProfileSnapshot::default()
        };

        let delta = persist_profile_delta(&previous, &current).expect("blocks were profiled");

        assert_eq!(delta.blocks, 25);
        assert_eq!(delta.store_commit_ms, 50);
        assert_eq!(delta.on_persist_ms, 12);
        assert_eq!(delta.mpt_ms, 3);
        assert_eq!(delta.transaction_loop_ms, 0);
    }

    #[test]
    fn persist_profile_delta_skips_idle_and_restarted_samples() {
        let sample = ExecutionProfileSnapshot {
            enabled: true,
            blocks: 10,
            ..ExecutionProfileSnapshot::default()
        };

        // No block since the previous sample.
        assert_eq!(persist_profile_delta(&sample, &sample), None);
        // Profiling was toggled: the new sample restarted from zero.
        let restarted = ExecutionProfileSnapshot::default();
        assert_eq!(persist_profile_delta(&sample, &restarted), None);
    }

    #[test]
    fn sample_persist_profile_delta_preserves_5s_baseline_across_1s_ticks() {
        let t0 = Instant::now();
        let mut reported_at = t0;
        let mut previous = None;

        let s0 = ExecutionProfileSnapshot {
            enabled: true,
            blocks: 10,
            store_commit: Duration::from_millis(100),
            ..ExecutionProfileSnapshot::default()
        };
        assert!(sample_persist_profile_delta(&mut previous, &mut reported_at, &s0, t0).is_none());

        // Intermediate 1s..4s ticks must NOT advance the baseline.
        for secs in 1..5 {
            let mid = ExecutionProfileSnapshot {
                enabled: true,
                blocks: 10 + secs,
                store_commit: Duration::from_millis(100 + secs * 25),
                ..ExecutionProfileSnapshot::default()
            };
            assert!(
                sample_persist_profile_delta(
                    &mut previous,
                    &mut reported_at,
                    &mid,
                    t0 + Duration::from_secs(secs),
                )
                .is_none()
            );
        }

        let s5 = ExecutionProfileSnapshot {
            enabled: true,
            blocks: 15,
            store_commit: Duration::from_millis(225),
            ..ExecutionProfileSnapshot::default()
        };
        let (interval, delta) = sample_persist_profile_delta(
            &mut previous,
            &mut reported_at,
            &s5,
            t0 + Duration::from_secs(5),
        )
        .expect("5s window emits cumulative delta");
        assert_eq!(interval, Duration::from_secs(5));
        assert_eq!(delta.blocks, 5);
        assert_eq!(delta.store_commit_ms, 125);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn peer_sample_reuses_the_height_table_and_distinguishes_actor_failure() {
        use std::net::{Ipv4Addr, SocketAddr};

        let mut settings = ProtocolSettings::default();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let local = system.local_node_state().await.unwrap();
        assert_eq!(sample_peer_height_and_count(&system).await, (0, Some(0)));
        let mut peak = 0;
        for (i, height) in [500, 501, 5000, 5001, 0, u32::MAX].into_iter().enumerate() {
            peak = peak.max(height);
            let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 12000 + i as u16));
            local.add_peer(addr, None, 0, 0, height);
            let expected = (
                system.max_peer_block_height().await.unwrap(),
                Some(system.peer_count().await.unwrap()),
            );
            assert_eq!(sample_peer_height_and_count(&system).await, expected);
            assert_eq!(expected, (peak, Some(i + 1)));
        }
        drop(local);
        system.clone().shutdown().await.unwrap();
        assert_eq!(sample_peer_height_and_count(&system).await, (0, None));
        assert!(system.peer_count().await.is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_role_sample_clears_ready_and_recovers_on_next_observation() {
        let mut settings = ProtocolSettings::default();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let config = NodeConfig {
            role: Some(crate::config::NodeRole::Full),
            ..Default::default()
        };
        let monitor = crate::ops::role::RoleMonitor::install(&system, &config)
            .unwrap()
            .unwrap();
        monitor.update(&system, None, None);
        assert!(monitor.status().ready);
        let worker = tokio::spawn(std::future::pending::<()>());
        worker.abort();
        finish_role_sample(&monitor, worker.await);
        let status = monitor.status();
        assert!(!status.ready);
        assert_eq!(status.state, "unavailable");
        assert_eq!(status.observed_height, None);
        monitor.update(&system, None, None);
        assert!(monitor.status().ready);
        system.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn metrics_pump_exits_on_background_shutdown() {
        let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
        let tasks = BackgroundTasks::new();
        let health_state = Arc::new(RwLock::new(crate::ops::health::HealthState::default()));

        let crash_height = Arc::new(std::sync::atomic::AtomicU32::new(u32::MAX));
        spawn_metrics_pump(
            &tasks,
            system.clone(),
            None,
            health_state,
            Some(Arc::clone(&crash_height)),
            None,
        );

        assert!(tasks.shutdown(Duration::from_secs(1)).await);
        assert_eq!(
            crash_height.load(std::sync::atomic::Ordering::Relaxed),
            system.current_block_index()
        );
        system.shutdown().await.expect("system shutdown");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn acceleration_snapshot_reads_the_live_system() {
        let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");

        let snapshot = collect_acceleration_snapshot(&system);

        // The in-memory provider runs no write buffer,
        // and no state service is registered, so every optional source is
        // absent instead of silently reporting zeros as measurements.
        assert!(snapshot.write_buffer.is_none());
        assert!(snapshot.state_root_node_cache.is_none());
        assert!(!snapshot.profiling_enabled);
        assert_eq!(
            snapshot.fast_path,
            neo_system::FastPathStatsSnapshot::default()
        );
        assert_eq!(
            snapshot.execution_mode,
            neo_system::ExecutionMode::default()
        );

        let text = snapshot.export_prometheus();
        assert!(text.contains("neo_storage_acceleration_enabled{component=\"write_buffer\"} 0"));
        assert!(text.contains("neo_execution_profiling_enabled 0"));
        assert!(text.contains("neo_native_hook_seconds_total{phase=\"on_persist\"} 0"));

        system.shutdown().await.expect("system shutdown");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn collecting_acceleration_metrics_is_observation_only() {
        let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
        let stats = system.execution_stats();
        let before = stats.fast_path_snapshot();

        let first = collect_acceleration_snapshot(&system);
        let second = collect_acceleration_snapshot(&system);

        // Two consecutive reads observe exactly the same values, so collection
        // neither advances a counter nor consumes a one-shot snapshot.
        assert_eq!(first.fast_path, second.fast_path);
        assert_eq!(first.execution_mode, second.execution_mode);
        assert_eq!(first.mpt_seconds, second.mpt_seconds);
        assert_eq!(first.native_hook_seconds, second.native_hook_seconds);
        assert_eq!(stats.fast_path_snapshot(), before);
        assert_eq!(first.fast_path, before);
        assert_eq!(system.execution_mode(), first.execution_mode);

        system.shutdown().await.expect("system shutdown");
    }
}
