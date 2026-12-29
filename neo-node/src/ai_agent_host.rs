//! `NeoSystem` adapters for the reverse-injected AI diagnostics runtime.

use crate::startup::BackgroundTasks;
use async_trait::async_trait;
use neo_cryptography::{Crypto, Hex};
use neo_primitives::codec::BinaryWriter;
use neo_primitives::{UInt160, UInt256};
use neo_probe::ai_agent::{
    AdmissionVerdict, AiConstitution, ChainBlockHash, ChainHost, ConsensusHost, DiagnosticsSection,
    DurableActionStore, ExecutionObservation, ExecutionObservationHost, MempoolHost,
    NetworkDefenseHost, P2pThreatPlane, PeerObservation, PeerThreatSample, ProbeCompletion,
    ProbeControl, ProbeHost, ProbeJob, ProbeSession, ProbeSessionConfig, ProbeSubmissionError,
    QuarantineConfig, QuarantineExpiryReview, QuarantineMetadata, ResourceHealthHost,
    ResourceHealthPlane, RpcOffenderSample, RpcPressurePlane, RpcShieldHost, RuntimeHost,
    SenderQuarantine, UnsignedTransaction, is_sender_authorized_failure,
};
use neo_probe::containment::NativeProbeContainment;
use neo_probe::controller::{
    ProbeContextRechecker, ProbeController, ProbeControllerConfig, ProbeControllerResult,
    ProbeVerdict, probe_context_matches, validate_probe_startup,
};
use neo_probe::{ProbeRequestFrame, SnapshotInput};
use neo_system::mempool::{
    QuarantineConfig as MempoolQuarantineConfig, QuarantineMetadata as MempoolQuarantineMetadata,
};
use neo_system::{NeoSystem, TransactionExecutionObservation};
use parking_lot::{Mutex as ParkingMutex, RwLock as ParkingRwLock};
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Late-bound bridge giving [`RpcShieldHost`] live telemetry and cap control
/// once the RPC server listener finishes starting.
#[derive(Debug, Default)]
pub(crate) struct RpcShieldBinding {
    server: OnceLock<Weak<ParkingRwLock<neo_rpc_server::RpcServer>>>,
    prev_sample: ParkingMutex<Option<(Instant, u64, u64, u64, u64)>>,
    protected_peers: ParkingMutex<Vec<IpAddr>>,
}

impl RpcShieldBinding {
    pub(crate) fn bind(&self, server: &Arc<ParkingRwLock<neo_rpc_server::RpcServer>>) {
        let _ = self.server.set(Arc::downgrade(server));
    }

    pub(crate) fn set_protected_peers(&self, peers: Vec<IpAddr>) {
        *self.protected_peers.lock() = peers;
    }

    fn server(&self) -> Option<Arc<ParkingRwLock<neo_rpc_server::RpcServer>>> {
        self.server.get().and_then(Weak::upgrade)
    }
}

impl RpcShieldHost for RpcShieldBinding {
    fn rpc_pressure_snapshot(&self) -> RpcPressurePlane {
        let Some(server) = self.server() else {
            return RpcPressurePlane::default();
        };
        let Some(guard) = server.try_read() else {
            return RpcPressurePlane::default();
        };
        let (req_total, err_total, active_ws) = guard.rpc_telemetry_counts();
        let (in_flight, effective_cap, configured_max, rejected_total) =
            guard.heavy_call_limiter().stats();
        let (blocked_total, rate_limit_cost_multiplier, active_throttled_ips, offending_ips) =
            guard.rate_limiter().map_or((0, 1, 0, Vec::new()), |rl| {
                let offenders = rl
                    .top_flooding_ips(8)
                    .into_iter()
                    .map(|(ip, blocked_requests)| RpcOffenderSample {
                        ip: ip.to_string(),
                        blocked_requests,
                    })
                    .collect();
                (
                    rl.blocked_total(),
                    rl.cost_multiplier(),
                    rl.active_throttled_ip_count(),
                    offenders,
                )
            });
        drop(guard);

        let now = Instant::now();
        let (requests_per_sec, errors_per_sec, heavy_rejected_delta, rate_limited_delta) = {
            let mut prev = self.prev_sample.lock();
            if let Some((prev_t, prev_req, prev_err, prev_rej, prev_rl)) = *prev {
                let elapsed = now.saturating_duration_since(prev_t).as_secs_f64();
                if elapsed > 0.05 {
                    let rps = (req_total.saturating_sub(prev_req) as f64 / elapsed).round() as u64;
                    let eps = (err_total.saturating_sub(prev_err) as f64 / elapsed).round() as u64;
                    let rej_delta = rejected_total.saturating_sub(prev_rej);
                    let rl_delta = blocked_total.saturating_sub(prev_rl);
                    *prev = Some((now, req_total, err_total, rejected_total, blocked_total));
                    (rps, eps, rej_delta, rl_delta)
                } else {
                    (0, 0, 0, 0)
                }
            } else {
                *prev = Some((now, req_total, err_total, rejected_total, blocked_total));
                (0, 0, 0, 0)
            }
        };

        RpcPressurePlane {
            requests_per_sec,
            errors_per_sec,
            heavy_in_flight: in_flight,
            heavy_effective_cap: effective_cap,
            heavy_configured_max: configured_max,
            heavy_rejected_delta,
            active_ws_sessions: active_ws,
            rate_limited_delta,
            rate_limit_cost_multiplier,
            active_throttled_ips,
            offending_ips,
        }
    }

    fn set_heavy_rpc_cap(&self, cap: usize) -> Result<usize, String> {
        let Some(server) = self.server() else {
            return Err("RPC server not yet bound".to_owned());
        };
        let limiter = server.read().heavy_call_limiter();
        Ok(limiter.set_effective_cap(cap))
    }

    fn restore_heavy_rpc_cap(&self) -> Result<usize, String> {
        let Some(server) = self.server() else {
            return Err("RPC server not yet bound".to_owned());
        };
        let limiter = server.read().heavy_call_limiter();
        let (_, _, max_cap, _) = limiter.stats();
        Ok(limiter.set_effective_cap(max_cap))
    }

    fn set_emergency_shed_expensive(&self, shed: bool) {
        if let Some(server) = self.server() {
            server.read().set_emergency_shed_expensive(shed);
        }
    }

    fn throttle_client_ip(&self, ip: IpAddr, ttl_ms: u64, _reason: &str) -> Result<(), String> {
        let ip = AiConstitution::normalize_ip(ip);
        let protected = self.protected_peers.lock();
        if AiConstitution::is_protected_ip(ip, &protected) {
            return Err(format!(
                "refused to throttle constitutionally protected IP {ip}"
            ));
        }
        drop(protected);
        let Some(server) = self.server() else {
            return Err("RPC server not yet bound".to_owned());
        };
        let Some(limiter) = server.read().rate_limiter() else {
            return Err("RPC rate limiter is disabled".to_owned());
        };
        let clamped = AiConstitution::clamp_lease_ttl_ms(ttl_ms);
        limiter.throttle_ip(ip, clamped);
        Ok(())
    }

    fn release_client_ip(&self, ip: IpAddr) -> bool {
        let ip = AiConstitution::normalize_ip(ip);
        self.server()
            .and_then(|s| s.read().rate_limiter())
            .is_some_and(|rl| rl.release_ip(&ip))
    }

    fn set_rate_limit_multiplier(&self, multiplier: u32) -> Result<u32, String> {
        let Some(server) = self.server() else {
            return Err("RPC server not yet bound".to_owned());
        };
        let Some(limiter) = server.read().rate_limiter() else {
            return Err("RPC rate limiter is disabled".to_owned());
        };
        Ok(limiter.set_cost_multiplier(multiplier))
    }

    fn restore_rate_limit_multiplier(&self) -> Result<u32, String> {
        let Some(server) = self.server() else {
            return Err("RPC server not yet bound".to_owned());
        };
        let Some(limiter) = server.read().rate_limiter() else {
            return Err("RPC rate limiter is disabled".to_owned());
        };
        Ok(limiter.set_cost_multiplier(1))
    }

    fn rate_limit_multiplier(&self) -> u32 {
        self.server()
            .and_then(|s| s.read().rate_limiter())
            .map_or(1, |rl| rl.cost_multiplier())
    }
}

struct SystemAiAgentHost {
    system: Arc<NeoSystem>,
    /// Node task registry: the two forwarding tasks of this host are tracked
    /// and stop on the node's cooperative shutdown signal.
    tasks: BackgroundTasks,
    /// Seed and trusted peer IPs constitutionally shielded from AI bans.
    protected_peers: Vec<IpAddr>,
    /// Optional persistent storage directory used for disk pressure checks & hygiene.
    storage_dir: Option<std::path::PathBuf>,
    /// Configured process RSS budget in bytes (0 = default 8 GiB).
    rss_budget_bytes: u64,
}

#[cfg(test)]
pub(crate) fn runtime_host(system: Arc<NeoSystem>, tasks: BackgroundTasks) -> RuntimeHost {
    runtime_host_with_defense(system, tasks, Vec::new()).0
}

#[cfg(test)]
pub(crate) fn runtime_host_with_defense(
    system: Arc<NeoSystem>,
    tasks: BackgroundTasks,
    protected_peers: Vec<IpAddr>,
) -> (RuntimeHost, Arc<RpcShieldBinding>) {
    runtime_host_with_resources(system, tasks, protected_peers, None, 0)
}

pub(crate) fn runtime_host_with_resources(
    system: Arc<NeoSystem>,
    tasks: BackgroundTasks,
    protected_peers: Vec<IpAddr>,
    storage_dir: Option<std::path::PathBuf>,
    rss_budget_bytes: u64,
) -> (RuntimeHost, Arc<RpcShieldBinding>) {
    let shield = Arc::new(RpcShieldBinding::default());
    shield.set_protected_peers(protected_peers.clone());
    let host = Arc::new(SystemAiAgentHost {
        system,
        tasks,
        protected_peers,
        storage_dir,
        rss_budget_bytes,
    });
    let runtime_host = RuntimeHost {
        chain: host.clone(),
        mempool: host.clone(),
        execution: host.clone(),
        probe: host.clone(),
        network_defense: host.clone(),
        rpc_shield: shield.clone(),
        resource_health: host.clone(),
        consensus: host,
    };
    (runtime_host, shield)
}

impl ResourceHealthHost for SystemAiAgentHost {
    fn resource_health_snapshot(&self) -> ResourceHealthPlane {
        let budget = if self.rss_budget_bytes == 0 {
            crate::ops::memory_guard::DEFAULT_RSS_BUDGET_BYTES
        } else {
            self.rss_budget_bytes
        };
        let guard = crate::ops::memory_guard::MemoryBudgetGuard::new(budget);
        let rss_mb = guard.sample_rss_bytes().unwrap_or(0) / (1024 * 1024);
        let memory_pressure_level = match guard.pressure_level() {
            crate::ops::memory_guard::MemoryPressureLevel::Normal => 0,
            crate::ops::memory_guard::MemoryPressureLevel::Elevated => 1,
            crate::ops::memory_guard::MemoryPressureLevel::Critical => 2,
        };
        let (free_disk_mb, disk_pressure_level) = self
            .storage_dir
            .as_deref()
            .and_then(crate::ops::doctor::probe_storage_free_bytes)
            .map_or((0, 0), |bytes| {
                let mb = bytes / (1024 * 1024);
                let lvl = if bytes < 1024 * 1024 * 1024 {
                    2
                } else if bytes < 10 * 1024 * 1024 * 1024 {
                    1
                } else {
                    0
                };
                (mb, lvl)
            });
        let (unhealthy_tasks, task_restarts) = self.tasks.health_registry().summary();
        let recovered_crashes = crate::ops::crash_recovery::recovered_crashes_count();
        ResourceHealthPlane {
            memory_pressure_level,
            rss_mb,
            evidence_queue_fill_bps: 0,
            free_disk_mb,
            disk_pressure_level,
            unhealthy_tasks,
            task_restarts,
            recovered_crashes,
        }
    }

    fn task_supervisor_status(&self) -> Vec<serde_json::Value> {
        self.tasks
            .health_registry()
            .snapshot()
            .into_iter()
            .filter_map(|s| serde_json::to_value(s).ok())
            .collect()
    }

    fn perform_disk_hygiene(&self) -> Result<u64, String> {
        let mut reclaimed = 0u64;
        if let Some(dir) = self.storage_dir.as_deref() {
            let fr_dir = dir.join("flight-recorder");
            if let Ok(entries) = std::fs::read_dir(&fr_dir) {
                let mut files: Vec<(String, std::path::PathBuf, u64)> = entries
                    .flatten()
                    .filter_map(|e| {
                        let name = e.file_name().into_string().ok()?;
                        if name.starts_with("flight-snapshot-") && name.ends_with(".jsonl") {
                            let len = e.metadata().ok().map_or(0, |m| m.len());
                            Some((name, e.path(), len))
                        } else {
                            None
                        }
                    })
                    .collect();
                files.sort_by(|a, b| a.0.cmp(&b.0));
                let remove_n = files.len().saturating_sub(8);
                for (_, path, len) in files.into_iter().take(remove_n) {
                    if std::fs::remove_file(&path).is_ok() {
                        reclaimed = reclaimed.saturating_add(len);
                    }
                }
            }
        }
        let now = neo_primitives::time_provider::unix_millis();
        let _ = self.system.tx_firewall().prune_expired(now);
        Ok(reclaimed)
    }
}

pub(crate) struct ConsensusRecoveryBridge {
    has_unpersisted_commit: std::sync::atomic::AtomicBool,
    notify: Arc<tokio::sync::Notify>,
}

impl ConsensusRecoveryBridge {
    fn new() -> Self {
        Self {
            has_unpersisted_commit: std::sync::atomic::AtomicBool::new(false),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

type ConsensusRecoveryEntry = (std::sync::Weak<NeoSystem>, Arc<ConsensusRecoveryBridge>);

fn consensus_recovery_registry() -> &'static parking_lot::Mutex<Vec<ConsensusRecoveryEntry>> {
    static REGISTRY: OnceLock<parking_lot::Mutex<Vec<ConsensusRecoveryEntry>>> = OnceLock::new();
    REGISTRY.get_or_init(|| parking_lot::Mutex::new(Vec::new()))
}

pub(crate) fn consensus_recovery_bridge(system: &Arc<NeoSystem>) -> Arc<ConsensusRecoveryBridge> {
    let mut reg = consensus_recovery_registry().lock();
    reg.retain(|(weak, _)| weak.strong_count() > 0);
    if let Some((_, existing)) = reg
        .iter()
        .find(|(weak, _)| weak.as_ptr() == Arc::as_ptr(system))
    {
        return Arc::clone(existing);
    }
    let bridge = Arc::new(ConsensusRecoveryBridge::new());
    reg.push((Arc::downgrade(system), Arc::clone(&bridge)));
    bridge
}

pub(crate) fn set_unpersisted_commit(system: &Arc<NeoSystem>, pending: bool) {
    consensus_recovery_bridge(system)
        .has_unpersisted_commit
        .store(pending, std::sync::atomic::Ordering::Release);
}

pub(crate) fn consensus_recovery_notify(system: &Arc<NeoSystem>) -> Arc<tokio::sync::Notify> {
    Arc::clone(&consensus_recovery_bridge(system).notify)
}

impl ConsensusHost for SystemAiAgentHost {
    fn has_unpersisted_commit(&self) -> bool {
        consensus_recovery_bridge(&self.system)
            .has_unpersisted_commit
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn recover_consensus(&self) -> Result<(), String> {
        // Trigger both sync/peer recovery and live ConsensusActor wake-up.
        let _ = self.system.task_manager_handle().recover_stalled_sync();
        let _ = self.system.local_node_handle().rebootstrap_seeds();
        consensus_recovery_bridge(&self.system).notify.notify_one();
        Ok(())
    }
}

static CONSENSUS_SNAPSHOT_RUNTIME: OnceLock<Weak<neo_probe::ai_agent::AiAgentRuntime>> =
    OnceLock::new();

pub(crate) fn register_consensus_snapshot_runtime(
    runtime: &Arc<neo_probe::ai_agent::AiAgentRuntime>,
) {
    let _ = CONSENSUS_SNAPSHOT_RUNTIME.set(Arc::downgrade(runtime));
}

pub(crate) fn try_export_live_consensus_snapshot(
    fields: std::collections::BTreeMap<String, serde_json::Value>,
) {
    if let Some(rt) = CONSENSUS_SNAPSHOT_RUNTIME.get().and_then(Weak::upgrade) {
        let _ = rt.try_export_consensus_snapshot(fields);
    }
}

impl NetworkDefenseHost for SystemAiAgentHost {
    fn peer_threat_snapshot(&self, misbehavior_threshold: i32) -> P2pThreatPlane {
        let Ok(Some(node)) = self.system.context().local_node_service() else {
            return P2pThreatPlane::default();
        };
        let (inbound_peers, outbound_peers) = node.connection_direction_counts();
        let connected_peers = node.connected_peers_count();
        let active_bans = node.active_ban_count();
        let misbehaving_peers = node
            .reputation_tracker()
            .try_misbehaving_peers(misbehavior_threshold, 16)
            .into_iter()
            .map(|(ip, score, violations)| PeerThreatSample {
                ip: ip.to_string(),
                reputation_score: score,
                violations,
            })
            .collect();
        P2pThreatPlane {
            connected_peers: u32::try_from(connected_peers).unwrap_or(u32::MAX),
            inbound_peers: u32::try_from(inbound_peers).unwrap_or(u32::MAX),
            outbound_peers: u32::try_from(outbound_peers).unwrap_or(u32::MAX),
            active_bans,
            misbehaving_peers,
        }
    }

    fn protected_peers(&self) -> Vec<IpAddr> {
        self.protected_peers.clone()
    }

    fn quarantine_peer_ip(&self, ip: IpAddr, ttl_ms: u64, reason: &str) -> Result<(), String> {
        let ip = AiConstitution::normalize_ip(ip);
        if AiConstitution::is_protected_ip(ip, &self.protected_peers) {
            return Err(format!("refused to ban constitutionally protected IP {ip}"));
        }
        let Ok(Some(node)) = self.system.context().local_node_service() else {
            return Err("P2P local node service unavailable".to_owned());
        };
        let connected = u32::try_from(node.connected_peers_count()).unwrap_or(u32::MAX);
        if connected <= AiConstitution::ABSOLUTE_MIN_HEALTHY_PEERS {
            return Err("anti-eclipse floor prevents banning additional peers".to_owned());
        }
        let clamped_ttl = AiConstitution::clamp_lease_ttl_ms(ttl_ms);
        node.ban_peer(ip, Duration::from_millis(clamped_ttl), reason.to_owned());
        // Actively tear down any live TCP session from this IP immediately.
        let _ = self
            .system
            .local_node_handle()
            .disconnect_ip(ip, "ai_quarantine");
        Ok(())
    }

    fn release_peer_ip(&self, ip: IpAddr) -> bool {
        let ip = AiConstitution::normalize_ip(ip);
        self.system
            .context()
            .local_node_service()
            .ok()
            .flatten()
            .is_some_and(|node| node.unban_peer(&ip))
    }

    fn recover_sync_stall(&self) -> Result<String, String> {
        self.system.task_manager_handle().recover_stalled_sync()?;
        Ok("recovered_stalled_sync".to_owned())
    }

    fn refresh_peer_swarm(&self) -> Result<String, String> {
        self.system.local_node_handle().rebootstrap_seeds()?;
        Ok("rebootstrapped_seeds".to_owned())
    }
}

/// Decoupled MCP 2.0 AI operations bridge backed by [`neo_probe::ai_agent::AiAgentRuntime`].
#[cfg(feature = "mcp")]
pub(crate) struct NodeMcpAiOpsBridge {
    runtime: Arc<neo_probe::ai_agent::AiAgentRuntime>,
}

#[cfg(feature = "mcp")]
impl NodeMcpAiOpsBridge {
    pub(crate) fn new(runtime: Arc<neo_probe::ai_agent::AiAgentRuntime>) -> Self {
        Self { runtime }
    }
}

#[cfg(feature = "mcp")]
impl neo_rpc_server::mcp::McpAiOpsBridge for NodeMcpAiOpsBridge {
    fn constitution(&self) -> serde_json::Value {
        AiConstitution::manifest_json()
    }

    fn perceive_node(&self) -> serde_json::Value {
        self.runtime
            .fresh_perception()
            .and_then(|snapshot| serde_json::to_value(snapshot).ok())
            .unwrap_or_else(|| {
                serde_json::json!({
                    "available": false,
                    "reason": "fresh_perception_unavailable"
                })
            })
    }

    fn active_defenses(&self) -> serde_json::Value {
        serde_json::to_value(self.runtime.active_defense_leases()).unwrap_or_default()
    }

    fn query_episodic_memory(&self, query: &str, limit: usize) -> serde_json::Value {
        serde_json::to_value(self.runtime.query_episodes(query, limit)).unwrap_or_default()
    }

    fn list_learned_skills(&self) -> serde_json::Value {
        serde_json::to_value(self.runtime.list_learned_skills()).unwrap_or_default()
    }

    fn read_learned_skill(&self, slug: &str) -> Option<String> {
        self.runtime.read_learned_skill(slug)
    }

    fn read_learned_skill_bounded(&self, slug: &str, max_bytes: usize) -> std::io::Result<String> {
        self.runtime.read_learned_skill_bounded(slug, max_bytes)
    }

    fn propose_defense(&self, proposal: serde_json::Value) -> Result<serde_json::Value, String> {
        let parsed: neo_probe::ai_agent::DefenseProposal = serde_json::from_value(proposal)
            .map_err(|err| format!("invalid defense proposal: {err}"))?;
        let rt = Arc::clone(&self.runtime);
        let outcome = run_async_bridge(async move {
            rt.submit_defense_proposal(parsed)
                .await
                .map_err(|rej| format!("{}: {}", rej.code, rej.reason))
        })?;
        serde_json::to_value(outcome).map_err(|err| format!("serialization error: {err}"))
    }

    fn diagnose_node(&self) -> serde_json::Value {
        let rt = Arc::clone(&self.runtime);
        run_async_bridge(async move { rt.diagnose_now().await.map_err(|e| e.to_string()) })
            .ok()
            .and_then(|rep| serde_json::to_value(rep).ok())
            .unwrap_or_else(|| serde_json::json!({ "error": "diagnosis failed" }))
    }

    fn self_heal_status(&self) -> serde_json::Value {
        self.runtime.self_heal_status()
    }

    fn revoke_defense(&self, target: &str) -> Result<serde_json::Value, String> {
        self.runtime.revoke_defense(target)
    }

    fn block_target(
        &self,
        target: &str,
        ttl_ms: u64,
        reason: &str,
    ) -> Result<serde_json::Value, String> {
        self.runtime.block_target_direct(target, ttl_ms, reason)
    }

    fn throttle_traffic(
        &self,
        ip: Option<&str>,
        cost_multiplier: Option<u32>,
        ttl_ms: u64,
        reason: &str,
    ) -> Result<serde_json::Value, String> {
        self.runtime
            .throttle_traffic_direct(ip, cost_multiplier, ttl_ms, reason)
    }

    fn throttle_traffic_with_mempool(
        &self,
        ip: Option<&str>,
        cost_multiplier: Option<u32>,
        mempool_min_bump_bps: Option<u32>,
        ttl_ms: u64,
        reason: &str,
    ) -> Result<serde_json::Value, String> {
        self.runtime.throttle_traffic_direct_with_mempool(
            ip,
            cost_multiplier,
            mempool_min_bump_bps,
            ttl_ms,
            reason,
        )
    }
}

/// Executes an async MCP bridge future without spawning a new OS thread and
/// Tokio reactor per request: reuses the active multi-threaded Tokio runtime
/// via `block_in_place` when available, or a single lazily initialized fallback
/// runtime otherwise.
#[cfg(feature = "mcp")]
fn run_async_bridge<T, F>(fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>> + Send + 'static,
    T: Send + 'static,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current()
        && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
    {
        return tokio::task::block_in_place(|| handle.block_on(fut));
    }
    static FALLBACK_RT: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> =
        std::sync::OnceLock::new();
    let rt = FALLBACK_RT
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("neo-mcp-ai-bridge")
                .enable_all()
                .build()
                .map_err(|err| format!("failed to build MCP bridge runtime: {err}"))
        })
        .as_ref()
        .map_err(Clone::clone)?;
    if tokio::runtime::Handle::try_current().is_ok() {
        // Inside a `current_thread` Tokio runtime, calling `rt.block_on` on the
        // same thread panics; dispatch onto the shared bridge worker instead.
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        rt.spawn(async move {
            let _ = tx.send(fut.await);
        });
        return rx
            .recv()
            .map_err(|_| "MCP bridge runtime task dropped before completing".to_owned())?;
    }
    rt.block_on(fut)
}

fn block_hash(hash: UInt256) -> ChainBlockHash {
    ChainBlockHash {
        display: hash.to_string(),
        canonical: canonical_block_hash(&hash),
    }
}

#[async_trait]
impl ChainHost for SystemAiAgentHost {
    fn current_block_index(&self) -> u32 {
        self.system.current_block_index()
    }

    fn state_root_lag_blocks(&self) -> u32 {
        let tip = self.system.current_block_index();
        self.system
            .state_store()
            .ok()
            .flatten()
            .and_then(|ss| ss.local_root_index_opt())
            .map_or(0, |root_idx| tip.saturating_sub(root_idx))
    }

    fn block_hash_at(&self, height: u32) -> Option<ChainBlockHash> {
        self.system.block_hash_at(height).map(block_hash)
    }

    async fn peer_observation(&self) -> Option<PeerObservation> {
        let node = self.system.context().local_node_service().ok().flatten()?;
        let peers = node.remote_nodes();
        Some(PeerObservation {
            connected_peers: u64::try_from(peers.len()).unwrap_or(u64::MAX),
            max_peer_height: peers
                .iter()
                .map(|peer| u64::from(peer.last_block_index))
                .max()
                .unwrap_or(0),
        })
    }

    fn unsigned_transaction(
        &self,
        transaction_hash: &str,
        observed_height: u32,
    ) -> Option<UnsignedTransaction> {
        let transaction_hash = UInt256::parse(transaction_hash).ok()?;
        let ledger = self.system.ledger_context();
        let transaction = ledger.get_transaction(&transaction_hash).or_else(|| {
            let block_hash = ledger.block_hash_at(observed_height)?;
            ledger
                .get_block(&block_hash)?
                .transactions
                .iter()
                .find(|transaction| {
                    transaction
                        .try_hash()
                        .is_ok_and(|hash| hash == transaction_hash)
                })
                .cloned()
        })?;
        let mut writer = BinaryWriter::new();
        transaction.serialize_unsigned(&mut writer).ok()?;
        Some(UnsignedTransaction {
            bytes: writer.into_bytes(),
            hash_hex: Hex::encode(transaction_hash.to_array()),
        })
    }

    fn transaction_script_hash(
        &self,
        transaction_hash: &str,
        observed_height: u32,
    ) -> Option<String> {
        let transaction_hash = UInt256::parse(transaction_hash).ok()?;
        let ledger = self.system.ledger_context();
        let transaction = ledger.get_transaction(&transaction_hash).or_else(|| {
            let block_hash = ledger.block_hash_at(observed_height)?;
            ledger
                .get_block(&block_hash)?
                .transactions
                .iter()
                .find(|tx| tx.try_hash().is_ok_and(|h| h == transaction_hash))
                .cloned()
        })?;
        Some(Hex::encode(Crypto::sha256(transaction.script())))
    }
}

pub(crate) fn mempool_quarantine_config(config: QuarantineConfig) -> MempoolQuarantineConfig {
    MempoolQuarantineConfig {
        automatic_enabled: config.automatic_enabled,
        max_entries: config.max_entries,
        max_ttl_ms: config.max_ttl_ms,
        selection_scan_budget: config.selection_scan_budget,
    }
}

impl MempoolHost for SystemAiAgentHost {
    fn configure(&self, config: QuarantineConfig, now_unix_ms: u64) -> Result<(), String> {
        self.system
            .mempool()
            .lock()
            .configure_quarantine(mempool_quarantine_config(config), now_unix_ms)
            .map_err(|error| error.to_string())
    }

    fn resolve_target(&self, target: &str, now_unix_ms: u64) -> Option<String> {
        let display = UInt256::parse(target).ok()?;
        let unprefixed = target
            .strip_prefix("0x")
            .or_else(|| target.strip_prefix("0X"))
            .unwrap_or(target);
        let natural = Hex::decode(unprefixed)
            .ok()
            .and_then(|bytes| UInt256::from_bytes(&bytes).ok())
            .filter(|hash| *hash != display);
        if let Some(natural) = natural {
            let mempool = self.system.mempool();
            let mut pool = mempool.lock();
            if pool.contains_key(&natural) || pool.is_quarantined(&natural, now_unix_ms) {
                return Some(natural.to_string());
            }
        }
        Some(display.to_string())
    }

    fn is_quarantined(&self, transaction_hash: &str, now_unix_ms: u64) -> bool {
        UInt256::parse(transaction_hash).is_ok_and(|hash| {
            self.system
                .mempool()
                .lock()
                .is_quarantined(&hash, now_unix_ms)
        })
    }

    fn quarantine(&self, metadata: QuarantineMetadata, now_unix_ms: u64) -> Result<(), String> {
        let transaction_hash =
            UInt256::parse(&metadata.transaction_hash).map_err(|error| error.to_string())?;
        self.system
            .mempool()
            .lock()
            .quarantine_transaction(
                MempoolQuarantineMetadata {
                    transaction_hash,
                    evidence_refs: metadata.evidence_refs,
                    context: metadata.context,
                    created_at_unix_ms: metadata.created_at_unix_ms,
                    expires_at_unix_ms: metadata.expires_at_unix_ms,
                    rule_version: metadata.rule_version,
                    episode: metadata.episode,
                    cumulative_active_ms: metadata.cumulative_active_ms,
                },
                now_unix_ms,
            )
            .map_err(|error| error.to_string())
    }

    fn release(&self, transaction_hash: &str) -> bool {
        UInt256::parse(transaction_hash)
            .is_ok_and(|hash| self.system.mempool().lock().release_quarantine(&hash))
    }

    fn observe_admissions(&self, observer: Arc<dyn Fn(AdmissionVerdict) + Send + Sync>) {
        let fw_weak = Arc::downgrade(self.system.tx_firewall());
        self.system
            .mempool()
            .lock()
            .set_admission_verdict(Some(Box::new(
                move |transaction, verdict, sender_witness_verified| {
                    // Runs under the mempool lock: keep constant-time and non-blocking.
                    // Never attribute rejections to a sender whose witness was not verified.
                    if !sender_witness_verified || !is_sender_authorized_failure(verdict.as_str()) {
                        return;
                    }
                    let (Some(sender), Ok(hash)) = (
                        neo_system::mempool::MemoryPool::effective_sender(transaction),
                        transaction.try_hash(),
                    ) else {
                        return;
                    };
                    if let Some(fw) = fw_weak.upgrade() {
                        fw.try_record_sender_strike_signal(
                            sender,
                            neo_primitives::time_provider::unix_millis(),
                            16,
                        );
                    }
                    observer(AdmissionVerdict {
                        sender: sender.to_string(),
                        transaction_hash: hash.to_string(),
                        verdict: verdict.as_str(),
                    });
                },
            )));
    }

    fn quarantine_sender(
        &self,
        request: SenderQuarantine,
        now_unix_ms: u64,
    ) -> Result<usize, String> {
        let sender = UInt160::from_str(&request.sender).map_err(|error| error.to_string())?;
        Ok(self
            .system
            .mempool()
            .lock()
            .quarantine_sender_transactions(
                &sender,
                request.limit,
                request.evidence_refs,
                &request.context,
                &request.rule_version,
                request.ttl_ms,
                now_unix_ms,
            )
            .len())
    }

    fn take_quarantine_expiry_reviews(
        &self,
        now_unix_ms: u64,
        limit: usize,
    ) -> Vec<QuarantineExpiryReview> {
        self.system
            .mempool()
            .lock()
            .take_quarantine_expiry_reviews(now_unix_ms, limit)
            .into_iter()
            .map(|review| QuarantineExpiryReview {
                transaction_hash: review.transaction_hash.to_string(),
                rule_version: review.rule_version,
            })
            .collect()
    }

    fn pool_counts(&self) -> Option<(usize, usize, usize)> {
        let pool = self.system.mempool();
        let guard = pool.try_lock()?;
        Some((
            guard.verified_count(),
            guard.unverified_count(),
            guard.capacity,
        ))
    }

    fn ai_fee_floor_bps(&self) -> u32 {
        self.system
            .mempool()
            .try_lock()
            .map_or(10_000, |pool| pool.ai_fee_floor_bps())
    }

    fn set_ai_fee_floor_bps(&self, bps: u32) -> Result<u32, String> {
        let clamped = AiConstitution::clamp_fee_floor_bps(bps);
        Ok(self.system.mempool().lock().set_ai_fee_floor_bps(clamped))
    }

    fn blacklist_target(
        &self,
        target_spec: &str,
        ttl_ms: u64,
        reason: &str,
        now_unix_ms: u64,
    ) -> Result<usize, String> {
        let dim = neo_system::mempool::BlacklistDimension::parse_spec(target_spec)?;
        let entry =
            self.system
                .blacklist_and_evict(dim, ttl_ms, reason, "ai_agent", false, now_unix_ms);
        Ok(entry.evicted_count)
    }

    fn unblacklist_target(&self, target_spec: &str) -> bool {
        neo_system::mempool::BlacklistDimension::parse_spec(target_spec)
            .is_ok_and(|dim| self.system.tx_firewall().unblacklist(&dim))
    }

    fn active_blacklists(&self, now_unix_ms: u64) -> Vec<serde_json::Value> {
        self.system
            .tx_firewall()
            .snapshot_active(now_unix_ms)
            .into_iter()
            .filter_map(|e| serde_json::to_value(e).ok())
            .collect()
    }

    fn relieve_memory_pressure(&self, max_evict: usize) -> Result<usize, String> {
        let now = neo_primitives::time_provider::unix_millis();
        let _ = self.system.tx_firewall().prune_expired(now);
        Ok(self
            .system
            .mempool()
            .lock()
            .evict_lowest_fee_batch(max_evict))
    }

    fn firewall_telemetry(&self, now_unix_ms: u64) -> (usize, u64, Vec<String>, Vec<String>) {
        let fw = self.system.tx_firewall();
        let _ = fw.prune_expired(now_unix_ms);
        let (senders, scripts) = fw.drain_pending_offenders();
        (fw.active_count(), fw.hits_total(), senders, scripts)
    }

    fn set_mempool_anti_churn(
        &self,
        min_bump_bps: u32,
        max_txs_per_sender: Option<usize>,
    ) -> Result<(), String> {
        self.system
            .mempool()
            .lock()
            .set_ai_anti_churn_policy(min_bump_bps, max_txs_per_sender);
        Ok(())
    }

    fn clear_mempool_anti_churn(&self) -> Result<(), String> {
        self.system.mempool().lock().clear_ai_anti_churn_policy();
        Ok(())
    }

    fn mempool_anti_churn_bps(&self) -> u32 {
        self.system.mempool().lock().ai_anti_churn_bump_bps()
    }

    fn fee_escalation_telemetry(&self) -> (u64, u64, u32, Vec<String>) {
        let pool = self.system.mempool();
        let Some(mut guard) = pool.try_lock() else {
            return (0, 0, 0, Vec::new());
        };
        let (micro_bumps, replacements, bump_bps, offenders) =
            guard.drain_fee_escalation_telemetry();
        (
            micro_bumps,
            replacements,
            bump_bps,
            offenders.into_iter().map(|s| s.to_string()).collect(),
        )
    }
}

impl ExecutionObservationHost for SystemAiAgentHost {
    fn register_sink(&self, sink: mpsc::Sender<ExecutionObservation>) -> Result<(), String> {
        let (system_sink, mut system_receiver) = mpsc::channel(sink.max_capacity());
        self.system
            .register_transaction_execution_sink(system_sink)
            .map_err(|_| "canonical execution sink is already registered".to_owned())?;
        let shutdown = self.tasks.cancellation_token();
        self.tasks.spawn("ai-execution-observations", async move {
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    observation = system_receiver.recv() => {
                        let Some(observation) = observation else {
                            break;
                        };
                        match sink.try_send(plain_execution_observation(observation)) {
                            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                }
            }
        });
        Ok(())
    }
}

fn plain_execution_observation(
    observation: TransactionExecutionObservation,
) -> ExecutionObservation {
    ExecutionObservation {
        transaction_hash: observation.transaction_hash.to_string(),
        block_height: observation.block_height,
        block_hash: observation.block_hash.to_string(),
        execution_stage: observation.execution_stage.as_str().to_owned(),
        vm_state: format!("{:?}", observation.vm_state).to_ascii_uppercase(),
        exception_category: observation.exception_category.as_str().to_owned(),
        gas_consumed: observation.gas_consumed,
        schema_version: observation.schema_version,
        rule_version: observation.rule_version,
        observed_at_unix_ms: observation.observed_at_unix_ms,
    }
}

struct SystemProbeControl {
    controller: ProbeController,
    tasks: BackgroundTasks,
}

impl ProbeControl for SystemProbeControl {
    fn try_submit(&self, job: ProbeJob) -> Result<(), ProbeSubmissionError> {
        let snapshot = SnapshotInput::from_job(&job, Vec::new());
        let frame = ProbeRequestFrame::new(job, snapshot).map_err(|_| ProbeSubmissionError)?;
        let submission = self
            .controller
            .try_submit(frame)
            .map_err(|_| ProbeSubmissionError)?;
        let shutdown = self.tasks.cancellation_token();
        self.tasks.spawn("ai-probe-submission", async move {
            tokio::select! {
                // Dropping the `submission.wait()` future on cancellation drops
                // `ProbeSubmission`, whose `Drop` cancels the probe token.
                () = shutdown.cancelled() => {}
                _ = submission.wait() => {}
            }
        });
        Ok(())
    }
}

impl ProbeHost for SystemAiAgentHost {
    fn start(
        &self,
        section: &DiagnosticsSection,
        action_store: Option<&Arc<DurableActionStore>>,
        completions: mpsc::Sender<ProbeCompletion>,
    ) -> anyhow::Result<Option<ProbeSession>> {
        if !section.restricted_probe_enabled {
            return Ok(None);
        }
        let action_store = action_store
            .ok_or_else(|| anyhow::anyhow!("restricted probe requires the durable action store"))?;
        let config = validate_probe_startup(section, &NativeProbeContainment)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let session_config = probe_session_config(&config)
            .ok_or_else(|| anyhow::anyhow!("restricted probe worker binary is unreadable"))?;
        let rechecker = SystemProbeContextRechecker {
            system: Arc::clone(&self.system),
        };
        let controller =
            ProbeController::start(config, Arc::clone(action_store), Arc::new(rechecker))
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let mut controller_completions = controller.take_completions().ok_or_else(|| {
            anyhow::anyhow!("restricted probe completion stream was already consumed")
        })?;
        let shutdown = self.tasks.cancellation_token();
        self.tasks.spawn("ai-probe-completions", async move {
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    result = controller_completions.recv() => {
                        let Some(result) = result else {
                            break;
                        };
                        if completions.send(plain_probe_completion(result)).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(Some(ProbeSession {
            control: Arc::new(SystemProbeControl {
                controller,
                tasks: self.tasks.clone(),
            }),
            config: session_config,
        }))
    }
}

fn plain_probe_completion(result: ProbeControllerResult) -> ProbeCompletion {
    let ProbeControllerResult {
        operation_id,
        run_id,
        verdict,
    } = result;
    let result = match verdict {
        ProbeVerdict::Completed(result) => Some(result),
        ProbeVerdict::Uncertain(_) => None,
    };
    ProbeCompletion {
        operation_id,
        run_id,
        result,
    }
}

pub(crate) fn probe_session_config(config: &ProbeControllerConfig) -> Option<ProbeSessionConfig> {
    let worker_binary_hash = std::fs::read(&config.executable)
        .ok()
        .map(|bytes| Hex::encode(Crypto::sha256(&bytes)))?;
    Some(ProbeSessionConfig {
        replay_timeout_ms: u64::try_from(config.replay_timeout.as_millis()).unwrap_or(0),
        frame_limit_bytes: config.frame_limit_bytes,
        worker_binary_hash,
    })
}

struct SystemProbeContextRechecker {
    system: Arc<NeoSystem>,
}

impl ProbeContextRechecker for SystemProbeContextRechecker {
    fn is_current(&self, job: &ProbeJob) -> bool {
        let height = self.system.current_block_index();
        let Some(tip_hash) = self.system.block_hash_at(height) else {
            return false;
        };
        probe_context_matches(job, height, &canonical_block_hash(&tip_hash))
    }
}

/// Canonical unprefixed 64-character lowercase hex form of a block hash.
pub(crate) fn canonical_block_hash(hash: &UInt256) -> String {
    hash.as_ref()
        .iter()
        .rev()
        .fold(String::new(), |mut output, byte| {
            use std::fmt::Write as _;
            write!(output, "{byte:02x}").expect("formatting hex into a String cannot fail");
            output
        })
}
