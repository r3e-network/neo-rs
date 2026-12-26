//! Five-plane autonomous perception snapshots, SLI scoring, and deterministic anomaly detectors.

use crate::ai_agent::constitution::AiConstitution;
use crate::ai_agent::evidence::{
    EvidenceAuthority, EvidenceItem, EvidenceKind, EvidenceRecord, EvidenceSource,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;

/// Deterministic rule version identifying multi-plane autonomous anomaly findings.
pub const PERCEPTION_RULE_VERSION: &str = "neo-ai-perception-v1";

/// Chain synchronization and consensus liveness telemetry plane.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainConsensusPlane {
    /// Local committed ledger block height.
    pub local_height: u32,
    /// Highest advertised peer block height.
    pub max_peer_height: u32,
    /// Blocks between highest peer header/tip and local ledger height.
    pub header_lag_blocks: u32,
    /// Current dBFT consensus view number, if known.
    pub view_number: u32,
    /// Elapsed milliseconds since last observed block height advance.
    pub ms_since_last_block: u64,
    /// Blocks between ledger height and validated state root height, if enabled.
    pub state_root_lag_blocks: u32,
}

/// Summary of one misbehaving P2P peer observed by the node's reputation tracker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerThreatSample {
    /// Normalized peer IP address string.
    pub ip: String,
    /// Current reputation score (negative values indicate faults).
    pub reputation_score: i32,
    /// Cumulative recorded protocol violations for this peer.
    pub violations: u32,
}

/// P2P connectivity, symmetry, and threat telemetry plane.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct P2pThreatPlane {
    /// Total currently connected peers.
    pub connected_peers: u32,
    /// Currently connected inbound peers.
    pub inbound_peers: u32,
    /// Currently connected outbound peers.
    pub outbound_peers: u32,
    /// Count of active peer IP bans in the node ban list.
    pub active_bans: usize,
    /// Peers currently below the reputation misbehavior threshold.
    pub misbehaving_peers: Vec<PeerThreatSample>,
}

/// Summary of one offending RPC client IP exceeding rate limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcOffenderSample {
    /// Offending client IP address string.
    pub ip: String,
    /// Blocked requests recorded in the rolling window.
    pub blocked_requests: u32,
}

/// RPC throughput, heavy-call saturation, and load-shielding telemetry plane.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcPressurePlane {
    /// Observed RPC requests per second.
    pub requests_per_sec: u64,
    /// Observed RPC errors per second.
    pub errors_per_sec: u64,
    /// Number of heavy RPC calls currently executing.
    pub heavy_in_flight: usize,
    /// Active effective heavy-RPC concurrency cap.
    pub heavy_effective_cap: usize,
    /// Configured maximum heavy-RPC concurrency cap.
    pub heavy_configured_max: usize,
    /// Heavy-RPC rejections recorded during the current sampling window.
    pub heavy_rejected_delta: u64,
    /// Active upgraded WebSocket sessions.
    pub active_ws_sessions: usize,
    /// Requests blocked by per-IP rate limiting during the current sampling window.
    #[serde(default)]
    pub rate_limited_delta: u64,
    /// Active dynamic RPC request-cost multiplier (`1..=10`).
    #[serde(default)]
    pub rate_limit_cost_multiplier: u32,
    /// Number of client IPs currently under explicit temporary throttling.
    #[serde(default)]
    pub active_throttled_ips: usize,
    /// Top offending client IPs crossing blocked-request thresholds.
    #[serde(default)]
    pub offending_ips: Vec<RpcOffenderSample>,
}

/// Mempool congestion, fee-floor, and execution-fault telemetry plane.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MempoolExecutionPlane {
    /// Verified transactions in the mempool.
    pub verified_count: usize,
    /// Unverified transactions queued in the mempool.
    pub unverified_count: usize,
    /// Configured mempool transaction capacity.
    pub capacity: usize,
    /// Pool utilization in basis points (`0..=10_000`).
    pub fill_ratio_bps: u16,
    /// Active AI local fee floor multiplier in basis points (`10_000..=50_000`).
    pub ai_fee_floor_bps: u32,
    /// Sender-authorized admission refusals observed in the current window.
    pub recent_admission_failures: u64,
    /// Ratio of recent transaction executions that ended in VM `FAULT` (`0..=10_000`).
    pub recent_vm_fault_ratio_bps: u16,
    /// Count of active entries in the pre-consensus transaction anomaly firewall.
    #[serde(default)]
    pub active_blacklists: usize,
    /// Firewall rejections recorded during the current sampling window.
    #[serde(default)]
    pub firewall_hits_delta: u64,
    /// Effective sender hashes (`UInt160`) flagged by deterministic strikes.
    #[serde(default)]
    pub offending_senders: Vec<String>,
    /// Script SHA-256 hex fingerprints flagged by deterministic strikes.
    #[serde(default)]
    pub offending_scripts: Vec<String>,
    /// Micro-fee-escalation staircase/RBF events observed during the current window.
    #[serde(default)]
    pub micro_bump_events_delta: u64,
    /// Verified `Conflicts` RBF replacements observed during the current window.
    #[serde(default)]
    pub conflict_replacements_delta: u64,
    /// Active dynamic anti-churn fee-bump hysteresis in basis points (`0` = baseline).
    #[serde(default)]
    pub anti_churn_bump_bps: u32,
    /// Effective sender hashes flagged by verified micro-fee-escalation strikes.
    #[serde(default)]
    pub fee_escalation_senders: Vec<String>,
}

/// Host process memory pressure and diagnostics queue health plane.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceHealthPlane {
    /// Node memory pressure tier (`0`=normal, `1`=elevated, `2`=high, `3`=critical).
    pub memory_pressure_level: u8,
    /// Process resident/committed memory in MiB.
    pub rss_mb: u64,
    /// Evidence ingress queue utilization in basis points (`0..=10_000`).
    pub evidence_queue_fill_bps: u16,
    /// Free disk space on the node storage mount in MiB.
    #[serde(default)]
    pub free_disk_mb: u64,
    /// Disk pressure tier (`0`=ok, `1`=warn <10GiB, `2`=critical <1GiB).
    #[serde(default)]
    pub disk_pressure_level: u8,
    /// Number of background tasks currently backing off or circuit-broken.
    #[serde(default)]
    pub unhealthy_tasks: u32,
    /// Cumulative background task auto-restarts performed by the supervisor.
    #[serde(default)]
    pub task_restarts: u64,
    /// Cumulative crashes recovered during boot reconciliation.
    #[serde(default)]
    pub recovered_crashes: u64,
}

/// Composite service-level indicator score (`10_000` = fully healthy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeSliScore {
    /// Weighted aggregate SLI score in basis points (`0..=10_000`).
    pub overall_bps: u16,
    /// Sync and consensus liveness score in basis points.
    pub sync_bps: u16,
    /// P2P connectivity and eclipse-resistance score in basis points.
    pub p2p_bps: u16,
    /// RPC responsiveness and saturation headroom score in basis points.
    pub rpc_bps: u16,
    /// Mempool congestion and execution cleanliness score in basis points.
    pub mempool_bps: u16,
}

impl Default for NodeSliScore {
    fn default() -> Self {
        Self {
            overall_bps: 10_000,
            sync_bps: 10_000,
            p2p_bps: 10_000,
            rpc_bps: 10_000,
            mempool_bps: 10_000,
        }
    }
}

/// Unified five-plane perception snapshot sampled on each autonomous OODA tick.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodePerceptionSnapshot {
    /// Unix timestamp in milliseconds when this snapshot was sampled.
    pub captured_at_unix_ms: u64,
    /// Chain synchronization and consensus plane.
    pub chain: ChainConsensusPlane,
    /// P2P connectivity and threat plane.
    pub p2p: P2pThreatPlane,
    /// RPC load and heavy-call saturation plane.
    pub rpc: RpcPressurePlane,
    /// Mempool congestion and execution plane.
    pub mempool: MempoolExecutionPlane,
    /// Process resource and queue health plane.
    pub resources: ResourceHealthPlane,
    /// Deterministic SLI score derived from the five planes.
    pub sli: NodeSliScore,
}

impl NodePerceptionSnapshot {
    /// Computes and stores the deterministic [`NodeSliScore`] from the five planes.
    #[must_use]
    pub fn with_computed_sli(mut self) -> Self {
        self.sli = compute_sli(&self);
        self
    }
}

/// Computes a monotonic deterministic health score in `[0, 10_000]` basis points.
#[must_use]
pub fn compute_sli(snap: &NodePerceptionSnapshot) -> NodeSliScore {
    let lag_penalty = snap.chain.header_lag_blocks.saturating_mul(250).min(4_000);
    let stall_penalty = if snap.chain.ms_since_last_block > 30_000 {
        ((snap.chain.ms_since_last_block - 30_000) / 100).min(4_000) as u32
    } else {
        0
    };
    let root_penalty = snap
        .chain
        .state_root_lag_blocks
        .saturating_mul(50)
        .min(2_000);
    let sync_bps = 10_000u32
        .saturating_sub(lag_penalty)
        .saturating_sub(stall_penalty)
        .saturating_sub(root_penalty) as u16;

    let peer_penalty = if snap.p2p.connected_peers < AiConstitution::ABSOLUTE_MIN_HEALTHY_PEERS {
        let missing = AiConstitution::ABSOLUTE_MIN_HEALTHY_PEERS - snap.p2p.connected_peers;
        missing.saturating_mul(1_500).min(6_000)
    } else {
        0
    };
    let threat_penalty = (snap.p2p.misbehaving_peers.len() as u32)
        .saturating_mul(500)
        .min(3_000);
    let eclipse_penalty = if snap.p2p.connected_peers >= 4 && snap.p2p.outbound_peers == 0 {
        2_000
    } else {
        0
    };
    let p2p_bps = 10_000u32
        .saturating_sub(peer_penalty)
        .saturating_sub(threat_penalty)
        .saturating_sub(eclipse_penalty) as u16;

    let reject_penalty = snap.rpc.heavy_rejected_delta.saturating_mul(400).min(6_000) as u32;
    let sat_penalty = if snap.rpc.heavy_effective_cap > 0
        && snap.rpc.heavy_in_flight >= snap.rpc.heavy_effective_cap
    {
        1_500
    } else {
        0
    };
    let err_penalty = snap.rpc.errors_per_sec.saturating_mul(100).min(2_500) as u32;
    let flood_penalty = snap.rpc.rate_limited_delta.saturating_mul(25).min(3_000) as u32;
    let rpc_bps = 10_000u32
        .saturating_sub(reject_penalty)
        .saturating_sub(sat_penalty)
        .saturating_sub(err_penalty)
        .saturating_sub(flood_penalty) as u16;

    let fill_penalty = if snap.mempool.fill_ratio_bps > 7_000 {
        u32::from(snap.mempool.fill_ratio_bps - 7_000)
            .saturating_mul(2)
            .min(5_000)
    } else {
        0
    };
    let fault_penalty = u32::from(snap.mempool.recent_vm_fault_ratio_bps) / 2;
    let churn_penalty = snap
        .mempool
        .micro_bump_events_delta
        .saturating_mul(100)
        .min(3_500) as u32;
    let mempool_bps = 10_000u32
        .saturating_sub(fill_penalty)
        .saturating_sub(fault_penalty)
        .saturating_sub(churn_penalty) as u16;

    let mem_penalty = u32::from(snap.resources.memory_pressure_level)
        .saturating_mul(1_200)
        .min(3_600);
    let disk_penalty = u32::from(snap.resources.disk_pressure_level)
        .saturating_mul(1_500)
        .min(3_000);
    let task_penalty = snap
        .resources
        .unhealthy_tasks
        .saturating_mul(1_000)
        .min(3_000);
    let resource_penalty = mem_penalty
        .saturating_add(disk_penalty)
        .saturating_add(task_penalty);

    let overall_bps = ((u32::from(sync_bps) * 35
        + u32::from(p2p_bps) * 25
        + u32::from(rpc_bps) * 20
        + u32::from(mempool_bps) * 20)
        / 100)
        .saturating_sub(resource_penalty / 3) as u16;

    NodeSliScore {
        overall_bps,
        sync_bps,
        p2p_bps,
        rpc_bps,
        mempool_bps,
    }
}

/// Deterministic anomaly categories detected by [`AnomalyDetectorSuite`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnomalyKind {
    /// Block production or tip synchronization has stalled beyond threshold.
    ConsensusStall,
    /// One or more peers crossed the negative reputation threshold.
    P2pPeerMisbehavior,
    /// Outbound diversity collapsed while inbound peers dominate.
    P2pEclipseRisk,
    /// Heavy RPC concurrency is saturated with active rejections.
    RpcHeavySaturation,
    /// Mempool fill ratio exceeded the spam-defense threshold.
    MempoolSpamFlood,
    /// Recent transaction execution fault ratio spiked.
    ExecutionFaultSpike,
    /// A single authorized sender produced a burst of refused transactions.
    SenderAdmissionBurst,
    /// Block download / header sync frontier stalled despite peers advertising higher blocks.
    SyncFrontierStall,
    /// Host memory pressure reached Elevated/Critical level.
    MemoryPressureHigh,
    /// Storage mount free disk space dropped below safe threshold.
    DiskSpaceLow,
    /// Repeated identical deterministic toxic bytecode faults detected across transactions.
    ToxicScriptBurst,
    /// One or more supervised background subsystems are degraded or circuit-broken.
    SubsystemDegraded,
    /// A single client IP flooded RPC rate limits in the rolling window.
    RpcIpFloodDos,
    /// Distributed RPC flood pressure exceeded aggregate rate-limit or error thresholds.
    DistributedRpcDos,
    /// Monotonic micro-fee-bump staircase or micro-RBF sorting-churn DoS detected.
    MempoolFeeEscalationDos,
}

impl AnomalyKind {
    /// Stable lowercase identifier used in logs, episodes, and skill slugs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConsensusStall => "consensus_stall",
            Self::P2pPeerMisbehavior => "p2p_peer_misbehavior",
            Self::P2pEclipseRisk => "p2p_eclipse_risk",
            Self::RpcHeavySaturation => "rpc_heavy_saturation",
            Self::MempoolSpamFlood => "mempool_spam_flood",
            Self::ExecutionFaultSpike => "execution_fault_spike",
            Self::SenderAdmissionBurst => "sender_admission_burst",
            Self::SyncFrontierStall => "sync_frontier_stall",
            Self::MemoryPressureHigh => "memory_pressure_high",
            Self::DiskSpaceLow => "disk_space_low",
            Self::ToxicScriptBurst => "toxic_script_burst",
            Self::SubsystemDegraded => "subsystem_degraded",
            Self::RpcIpFloodDos => "rpc_ip_flood_dos",
            Self::DistributedRpcDos => "distributed_rpc_dos",
            Self::MempoolFeeEscalationDos => "mempool_fee_escalation_dos",
        }
    }
}

/// Constitutionally bounded adaptive detector thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdaptiveThresholds {
    /// Minimum refusals from one sender within window to trigger a burst finding.
    pub sender_burst_threshold: usize,
    /// Negative P2P reputation threshold triggering misbehavior detection.
    pub peer_misbehavior_score_threshold: i32,
    /// Heavy-RPC rejections per tick triggering adaptive load shedding.
    pub rpc_saturation_reject_threshold: u64,
    /// Mempool fill ratio (bps) triggering adaptive local fee-floor boost.
    pub mempool_spam_fill_bps: u16,
    /// Stall elapsed time (ms) triggering consensus stall detection.
    pub consensus_stall_ms: u64,
    /// Recent VM fault ratio (bps) triggering execution fault spike finding.
    pub vm_fault_spike_bps: u16,
    /// Default defense lease TTL in milliseconds.
    pub default_lease_ttl_ms: u64,
    /// Target local mempool fee-floor boost (bps) when defending against spam.
    pub mempool_defense_fee_bps: u32,
}

impl Default for AdaptiveThresholds {
    fn default() -> Self {
        Self {
            sender_burst_threshold: 64,
            peer_misbehavior_score_threshold: -50,
            rpc_saturation_reject_threshold: 3,
            mempool_spam_fill_bps: 8_500,
            consensus_stall_ms: 45_000,
            vm_fault_spike_bps: 3_000,
            default_lease_ttl_ms: 60_000,
            mempool_defense_fee_bps: 20_000,
        }
    }
}

impl AdaptiveThresholds {
    /// Clamps every tunable threshold strictly inside constitutional safety envelopes.
    #[must_use]
    pub fn clamp_constitutional(mut self) -> Self {
        self.sender_burst_threshold = self.sender_burst_threshold.clamp(8, 512);
        self.peer_misbehavior_score_threshold =
            self.peer_misbehavior_score_threshold.clamp(-500, -20);
        self.rpc_saturation_reject_threshold = self.rpc_saturation_reject_threshold.clamp(1, 100);
        self.mempool_spam_fill_bps = self.mempool_spam_fill_bps.clamp(5_000, 9_800);
        self.consensus_stall_ms = self.consensus_stall_ms.clamp(15_000, 300_000);
        self.vm_fault_spike_bps = self.vm_fault_spike_bps.clamp(500, 9_500);
        self.default_lease_ttl_ms = AiConstitution::clamp_lease_ttl_ms(self.default_lease_ttl_ms);
        self.mempool_defense_fee_bps =
            AiConstitution::clamp_fee_floor_bps(self.mempool_defense_fee_bps);
        self
    }
}

/// One deterministic anomaly finding bound to an integrity-hashed [`EvidenceRecord`].
#[derive(Debug, Clone)]
pub struct DetectedAnomaly {
    /// Detected anomaly category.
    pub kind: AnomalyKind,
    /// Optional target identifier (e.g., offending peer IP).
    pub target: Option<String>,
    /// Concise human-readable diagnostic summary.
    pub summary: String,
    /// Receiver-verifiable deterministic rule evidence record.
    pub evidence: EvidenceRecord,
}

/// Stateless deterministic anomaly detector suite over [`NodePerceptionSnapshot`].
#[derive(Debug, Clone, Copy, Default)]
pub struct AnomalyDetectorSuite;

impl AnomalyDetectorSuite {
    /// Evaluates all five perception planes and emits deterministic rule findings.
    #[must_use]
    pub fn detect(
        snap: &NodePerceptionSnapshot,
        thresholds: &AdaptiveThresholds,
    ) -> Vec<DetectedAnomaly> {
        let mut out = Vec::new();
        let height = snap.chain.local_height;
        let now = snap.captured_at_unix_ms.max(1);

        let mint = |suffix: &str,
                    kind: AnomalyKind,
                    target: Option<String>,
                    summary: String,
                    extra: BTreeMap<String, serde_json::Value>| {
            let mut fields = extra;
            fields.insert("rule_version".to_string(), json!(PERCEPTION_RULE_VERSION));
            fields.insert("anomaly".to_string(), json!(kind.as_str()));
            fields.insert("summary".to_string(), json!(summary));
            fields.insert("sli_overall_bps".to_string(), json!(snap.sli.overall_bps));
            if let Some(ref target_val) = target {
                fields.insert("target".to_string(), json!(target_val));
            }
            let id = format!("perc-{now}-{suffix}");
            let item = EvidenceItem::new(
                id,
                EvidenceKind::DetectorFinding,
                EvidenceSource::DeterministicDetector,
                height,
                fields,
            )
            .ok()?;
            let record = EvidenceRecord::new_with_context(
                item,
                EvidenceAuthority::DeterministicRule,
                now,
                None,
                height,
                None,
                PERCEPTION_RULE_VERSION,
            )
            .ok()?;
            Some(DetectedAnomaly {
                kind,
                target,
                summary,
                evidence: record,
            })
        };

        if snap.chain.ms_since_last_block >= thresholds.consensus_stall_ms
            && snap.chain.header_lag_blocks > 0
        {
            let mut fields = BTreeMap::new();
            fields.insert(
                "ms_since_last_block".to_string(),
                json!(snap.chain.ms_since_last_block),
            );
            fields.insert(
                "header_lag_blocks".to_string(),
                json!(snap.chain.header_lag_blocks),
            );
            if let Some(a) = mint(
                "stall",
                AnomalyKind::ConsensusStall,
                None,
                format!(
                    "chain stalled {}ms behind peers by {} blocks",
                    snap.chain.ms_since_last_block, snap.chain.header_lag_blocks
                ),
                fields,
            ) {
                out.push(a);
            }
        }

        for (idx, peer) in snap.p2p.misbehaving_peers.iter().enumerate() {
            if peer.reputation_score <= thresholds.peer_misbehavior_score_threshold {
                let mut fields = BTreeMap::new();
                fields.insert("peer_ip".to_string(), json!(peer.ip));
                fields.insert("reputation_score".to_string(), json!(peer.reputation_score));
                fields.insert("violations".to_string(), json!(peer.violations));
                if let Some(a) = mint(
                    &format!("peer-{idx}"),
                    AnomalyKind::P2pPeerMisbehavior,
                    Some(peer.ip.clone()),
                    format!(
                        "peer {} reputation {} crossed threshold {}",
                        peer.ip, peer.reputation_score, thresholds.peer_misbehavior_score_threshold
                    ),
                    fields,
                ) {
                    out.push(a);
                }
            }
        }

        if snap.p2p.connected_peers >= 4
            && snap.p2p.outbound_peers == 0
            && snap.p2p.inbound_peers >= snap.p2p.connected_peers
        {
            let mut fields = BTreeMap::new();
            fields.insert("inbound_peers".to_string(), json!(snap.p2p.inbound_peers));
            fields.insert("outbound_peers".to_string(), json!(snap.p2p.outbound_peers));
            if let Some(a) = mint(
                "eclipse",
                AnomalyKind::P2pEclipseRisk,
                None,
                "zero outbound peers while inbound peers dominate".to_string(),
                fields,
            ) {
                out.push(a);
            }
        }

        if snap.rpc.heavy_rejected_delta >= thresholds.rpc_saturation_reject_threshold {
            let mut fields = BTreeMap::new();
            fields.insert(
                "heavy_rejected_delta".to_string(),
                json!(snap.rpc.heavy_rejected_delta),
            );
            fields.insert(
                "heavy_in_flight".to_string(),
                json!(snap.rpc.heavy_in_flight),
            );
            fields.insert(
                "heavy_effective_cap".to_string(),
                json!(snap.rpc.heavy_effective_cap),
            );
            if let Some(a) = mint(
                "rpc",
                AnomalyKind::RpcHeavySaturation,
                None,
                format!(
                    "heavy RPC rejected {} requests in window",
                    snap.rpc.heavy_rejected_delta
                ),
                fields,
            ) {
                out.push(a);
            }
        }

        if snap.mempool.capacity > 0
            && snap.mempool.fill_ratio_bps >= thresholds.mempool_spam_fill_bps
        {
            let mut fields = BTreeMap::new();
            fields.insert(
                "fill_ratio_bps".to_string(),
                json!(snap.mempool.fill_ratio_bps),
            );
            fields.insert(
                "verified_count".to_string(),
                json!(snap.mempool.verified_count),
            );
            fields.insert("capacity".to_string(), json!(snap.mempool.capacity));
            if let Some(a) = mint(
                "mempool",
                AnomalyKind::MempoolSpamFlood,
                None,
                format!(
                    "mempool utilization {}bps exceeded {}bps",
                    snap.mempool.fill_ratio_bps, thresholds.mempool_spam_fill_bps
                ),
                fields,
            ) {
                out.push(a);
            }
        }

        if snap.mempool.recent_vm_fault_ratio_bps >= thresholds.vm_fault_spike_bps {
            let mut fields = BTreeMap::new();
            fields.insert(
                "recent_vm_fault_ratio_bps".to_string(),
                json!(snap.mempool.recent_vm_fault_ratio_bps),
            );
            if let Some(a) = mint(
                "faults",
                AnomalyKind::ExecutionFaultSpike,
                None,
                format!(
                    "recent VM fault ratio {}bps exceeded {}bps",
                    snap.mempool.recent_vm_fault_ratio_bps, thresholds.vm_fault_spike_bps
                ),
                fields,
            ) {
                out.push(a);
            }
        }

        if snap.chain.header_lag_blocks > 0
            && snap.chain.ms_since_last_block >= thresholds.consensus_stall_ms
        {
            let mut fields = BTreeMap::new();
            fields.insert(
                "header_lag_blocks".to_string(),
                json!(snap.chain.header_lag_blocks),
            );
            fields.insert(
                "ms_since_last_block".to_string(),
                json!(snap.chain.ms_since_last_block),
            );
            if let Some(a) = mint(
                "sync_frontier",
                AnomalyKind::SyncFrontierStall,
                None,
                format!(
                    "sync frontier stalled {}ms with {} blocks lag",
                    snap.chain.ms_since_last_block, snap.chain.header_lag_blocks
                ),
                fields,
            ) {
                out.push(a);
            }
        }

        if snap.resources.memory_pressure_level >= 1 {
            let mut fields = BTreeMap::new();
            fields.insert(
                "memory_pressure_level".to_string(),
                json!(snap.resources.memory_pressure_level),
            );
            fields.insert("rss_mb".to_string(), json!(snap.resources.rss_mb));
            if let Some(a) = mint(
                "memory",
                AnomalyKind::MemoryPressureHigh,
                None,
                format!(
                    "memory pressure level {} ({} MiB RSS)",
                    snap.resources.memory_pressure_level, snap.resources.rss_mb
                ),
                fields,
            ) {
                out.push(a);
            }
        }

        if snap.resources.disk_pressure_level >= 1 {
            let mut fields = BTreeMap::new();
            fields.insert(
                "disk_pressure_level".to_string(),
                json!(snap.resources.disk_pressure_level),
            );
            fields.insert(
                "free_disk_mb".to_string(),
                json!(snap.resources.free_disk_mb),
            );
            if let Some(a) = mint(
                "disk",
                AnomalyKind::DiskSpaceLow,
                None,
                format!(
                    "disk pressure level {} ({} MiB free)",
                    snap.resources.disk_pressure_level, snap.resources.free_disk_mb
                ),
                fields,
            ) {
                out.push(a);
            }
        }

        if snap.resources.unhealthy_tasks > 0 {
            let mut fields = BTreeMap::new();
            fields.insert(
                "unhealthy_tasks".to_string(),
                json!(snap.resources.unhealthy_tasks),
            );
            fields.insert(
                "task_restarts".to_string(),
                json!(snap.resources.task_restarts),
            );
            if let Some(a) = mint(
                "tasks",
                AnomalyKind::SubsystemDegraded,
                None,
                format!(
                    "{} supervised background task(s) degraded or circuit-broken",
                    snap.resources.unhealthy_tasks
                ),
                fields,
            ) {
                out.push(a);
            }
        }

        for (idx, offender) in snap.rpc.offending_ips.iter().enumerate() {
            if offender.blocked_requests >= 10 {
                let mut fields = BTreeMap::new();
                fields.insert("client_ip".to_string(), json!(offender.ip));
                fields.insert(
                    "blocked_requests".to_string(),
                    json!(offender.blocked_requests),
                );
                if let Some(a) = mint(
                    &format!("rpc-flood-{idx}"),
                    AnomalyKind::RpcIpFloodDos,
                    Some(offender.ip.clone()),
                    format!(
                        "RPC client {} triggered {} rate-limit blocks in window",
                        offender.ip, offender.blocked_requests
                    ),
                    fields,
                ) {
                    out.push(a);
                }
            }
        }

        if snap.rpc.rate_limited_delta >= 20
            || (snap.rpc.errors_per_sec >= 40 && snap.rpc.requests_per_sec >= 80)
        {
            let mut fields = BTreeMap::new();
            fields.insert(
                "rate_limited_delta".to_string(),
                json!(snap.rpc.rate_limited_delta),
            );
            fields.insert("errors_per_sec".to_string(), json!(snap.rpc.errors_per_sec));
            fields.insert(
                "requests_per_sec".to_string(),
                json!(snap.rpc.requests_per_sec),
            );
            if let Some(a) = mint(
                "rpc-ddos",
                AnomalyKind::DistributedRpcDos,
                None,
                format!(
                    "distributed RPC flood detected (rate_limited_delta={}, rps={}, err_rps={})",
                    snap.rpc.rate_limited_delta, snap.rpc.requests_per_sec, snap.rpc.errors_per_sec
                ),
                fields,
            ) {
                out.push(a);
            }
        }

        for (idx, sender) in snap.mempool.offending_senders.iter().enumerate() {
            let spec = if sender.starts_with("sender:") {
                sender.clone()
            } else {
                format!("sender:{sender}")
            };
            let mut fields = BTreeMap::new();
            fields.insert("sender".to_string(), json!(sender));
            if let Some(a) = mint(
                &format!("off-sender-{idx}"),
                AnomalyKind::SenderAdmissionBurst,
                Some(spec.clone()),
                format!("sender {sender} crossed anomaly strike threshold"),
                fields,
            ) {
                out.push(a);
            }
        }

        for (idx, script) in snap.mempool.offending_scripts.iter().enumerate() {
            let spec = if script.starts_with("script:") {
                script.clone()
            } else {
                format!("script:{script}")
            };
            let mut fields = BTreeMap::new();
            fields.insert("script_hash".to_string(), json!(script));
            if let Some(a) = mint(
                &format!("off-script-{idx}"),
                AnomalyKind::ToxicScriptBurst,
                Some(spec.clone()),
                format!("toxic bytecode script {script} crossed anomaly strike threshold"),
                fields,
            ) {
                out.push(a);
            }
        }

        for (idx, sender) in snap.mempool.fee_escalation_senders.iter().enumerate() {
            let spec = if sender.starts_with("sender:") {
                sender.clone()
            } else {
                format!("sender:{sender}")
            };
            let mut fields = BTreeMap::new();
            fields.insert("sender".to_string(), json!(sender));
            fields.insert(
                "micro_bump_events_delta".to_string(),
                json!(snap.mempool.micro_bump_events_delta),
            );
            fields.insert(
                "conflict_replacements_delta".to_string(),
                json!(snap.mempool.conflict_replacements_delta),
            );
            if let Some(a) = mint(
                &format!("fee-esc-sender-{idx}"),
                AnomalyKind::MempoolFeeEscalationDos,
                Some(spec),
                format!("sender {sender} triggered verified micro-fee-escalation DoS strikes"),
                fields,
            ) {
                out.push(a);
            }
        }

        if !snap.mempool.fee_escalation_senders.is_empty()
            || snap.mempool.micro_bump_events_delta >= 16
            || snap.mempool.conflict_replacements_delta >= 12
        {
            let mut fields = BTreeMap::new();
            fields.insert(
                "micro_bump_events_delta".to_string(),
                json!(snap.mempool.micro_bump_events_delta),
            );
            fields.insert(
                "conflict_replacements_delta".to_string(),
                json!(snap.mempool.conflict_replacements_delta),
            );
            fields.insert(
                "offending_sender_count".to_string(),
                json!(snap.mempool.fee_escalation_senders.len()),
            );
            if let Some(a) = mint(
                "fee-esc-pool",
                AnomalyKind::MempoolFeeEscalationDos,
                None,
                format!(
                    "mempool micro-fee-escalation sorting churn detected (micro_bumps={}, rbf_replacements={})",
                    snap.mempool.micro_bump_events_delta, snap.mempool.conflict_replacements_delta
                ),
                fields,
            ) {
                out.push(a);
            }
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perception_detects_multi_plane_anomalies_and_scores_sli() {
        let healthy = NodePerceptionSnapshot {
            captured_at_unix_ms: 1_000,
            chain: ChainConsensusPlane {
                local_height: 100,
                max_peer_height: 100,
                ..Default::default()
            },
            p2p: P2pThreatPlane {
                connected_peers: 8,
                inbound_peers: 4,
                outbound_peers: 4,
                ..Default::default()
            },
            rpc: RpcPressurePlane {
                heavy_effective_cap: 8,
                heavy_configured_max: 8,
                ..Default::default()
            },
            mempool: MempoolExecutionPlane {
                capacity: 1_000,
                ai_fee_floor_bps: 10_000,
                ..Default::default()
            },
            ..Default::default()
        }
        .with_computed_sli();
        assert_eq!(healthy.sli.overall_bps, 10_000);
        assert!(AnomalyDetectorSuite::detect(&healthy, &AdaptiveThresholds::default()).is_empty());

        let degraded = NodePerceptionSnapshot {
            captured_at_unix_ms: 2_000,
            chain: ChainConsensusPlane {
                local_height: 100,
                max_peer_height: 112,
                header_lag_blocks: 12,
                ms_since_last_block: 60_000,
                ..Default::default()
            },
            p2p: P2pThreatPlane {
                connected_peers: 8,
                inbound_peers: 8,
                outbound_peers: 0,
                misbehaving_peers: vec![PeerThreatSample {
                    ip: "198.51.100.77".to_string(),
                    reputation_score: -80,
                    violations: 5,
                }],
                ..Default::default()
            },
            rpc: RpcPressurePlane {
                heavy_in_flight: 4,
                heavy_effective_cap: 4,
                heavy_configured_max: 8,
                heavy_rejected_delta: 6,
                ..Default::default()
            },
            mempool: MempoolExecutionPlane {
                verified_count: 920,
                capacity: 1_000,
                fill_ratio_bps: 9_200,
                ai_fee_floor_bps: 10_000,
                recent_vm_fault_ratio_bps: 4_000,
                ..Default::default()
            },
            ..Default::default()
        }
        .with_computed_sli();

        assert!(degraded.sli.overall_bps < 7_000);
        let findings = AnomalyDetectorSuite::detect(&degraded, &AdaptiveThresholds::default());
        let kinds: Vec<AnomalyKind> = findings.iter().map(|f| f.kind).collect();
        assert!(kinds.contains(&AnomalyKind::ConsensusStall));
        assert!(kinds.contains(&AnomalyKind::P2pPeerMisbehavior));
        assert!(kinds.contains(&AnomalyKind::P2pEclipseRisk));
        assert!(kinds.contains(&AnomalyKind::RpcHeavySaturation));
        assert!(kinds.contains(&AnomalyKind::MempoolSpamFlood));
        assert!(kinds.contains(&AnomalyKind::ExecutionFaultSpike));
        assert!(
            findings
                .iter()
                .all(|f| f.evidence.verify_integrity().is_ok())
        );
    }
}
