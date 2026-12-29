use super::*;
/// Read-only chain and peer state host capability injected into [`AiAgentRuntime`].
#[async_trait]
pub trait ChainHost: Send + Sync {
    /// Returns the current local blockchain tip index.
    fn current_block_index(&self) -> u32;
    /// Returns the lag between ledger tip and verified/local state-root index.
    fn state_root_lag_blocks(&self) -> u32 {
        0
    }
    /// Returns display and canonical block hashes at `height`, if available.
    fn block_hash_at(&self, height: u32) -> Option<ChainBlockHash>;
    /// Queries a snapshot of connected peers and highest advertised peer block height.
    async fn peer_observation(&self) -> Option<PeerObservation>;
    /// Fetches raw unsigned transaction bytes and hash if available at `observed_height`.
    fn unsigned_transaction(
        &self,
        transaction_hash: &str,
        observed_height: u32,
    ) -> Option<UnsignedTransaction>;
    /// Returns the SHA-256 hex fingerprint of a transaction's NeoVM script, if available.
    fn transaction_script_hash(
        &self,
        _transaction_hash: &str,
        _observed_height: u32,
    ) -> Option<String> {
        None
    }
}

/// Bounded mempool quarantine and admission-observation capability injected into [`AiAgentRuntime`].
pub trait MempoolHost: Send + Sync {
    /// Applies bounded quarantine configuration to the mempool.
    fn configure(&self, config: QuarantineConfig, now_unix_ms: u64) -> Result<(), String>;
    /// Resolves a transaction target string to a canonical mempool transaction hash.
    fn resolve_target(&self, target: &str, now_unix_ms: u64) -> Option<String>;
    /// Returns `true` if `transaction_hash` is actively quarantined at `now_unix_ms`.
    fn is_quarantined(&self, transaction_hash: &str, now_unix_ms: u64) -> bool;
    /// Places `metadata.transaction_hash` into bounded local proposal quarantine.
    fn quarantine(&self, metadata: QuarantineMetadata, now_unix_ms: u64) -> Result<(), String>;
    /// Releases `transaction_hash` from local proposal quarantine, returning `true` if present.
    fn release(&self, transaction_hash: &str) -> bool;
    /// Installs the receiver of refused admissions. It is invoked while the
    /// mempool lock is held, so it must stay constant-time and must not call
    /// back into the mempool.
    fn observe_admissions(&self, observer: Arc<dyn Fn(AdmissionVerdict) + Send + Sync>);
    /// Labels at most `request.limit` pooled transactions of the sender and
    /// returns how many were labelled.
    fn quarantine_sender(
        &self,
        request: SenderQuarantine,
        now_unix_ms: u64,
    ) -> Result<usize, String>;
    /// Drains at most `limit` quarantine episodes that expired on their own.
    fn take_quarantine_expiry_reviews(
        &self,
        now_unix_ms: u64,
        limit: usize,
    ) -> Vec<QuarantineExpiryReview>;
    /// Returns `(verified_count, unverified_count, capacity)` if available.
    fn pool_counts(&self) -> Option<(usize, usize, usize)> {
        None
    }
    /// Returns the active local AI fee floor multiplier in basis points (`10_000` = `1.0x`).
    fn ai_fee_floor_bps(&self) -> u32 {
        10_000
    }
    /// Sets the local unconfirmed mempool fee floor multiplier (clamped `10_000..=50_000`).
    fn set_ai_fee_floor_bps(&self, _bps: u32) -> Result<u32, String> {
        Ok(10_000)
    }
    /// Blacklists a target (`tx:<u256>`, `sender:<u160>`, `script:<sha256>`, `contract:<u160>`)
    /// and immediately evicts matching unconfirmed transactions from the pool.
    fn blacklist_target(
        &self,
        _target_spec: &str,
        _ttl_ms: u64,
        _reason: &str,
        _now_unix_ms: u64,
    ) -> Result<usize, String> {
        Ok(0)
    }
    /// Removes a target specifier from the pre-consensus anomaly blacklist.
    fn unblacklist_target(&self, _target_spec: &str) -> bool {
        false
    }
    /// Returns active anomaly blacklist entries as JSON objects.
    fn active_blacklists(&self, _now_unix_ms: u64) -> Vec<serde_json::Value> {
        Vec::new()
    }
    /// Evicts up to `max_evict` lowest-fee unverified/verified transactions to relieve memory.
    fn relieve_memory_pressure(&self, _max_evict: usize) -> Result<usize, String> {
        Ok(0)
    }
    /// Returns `(active_blacklists, firewall_hits_total, offending_senders, offending_scripts)`.
    fn firewall_telemetry(&self, _now_unix_ms: u64) -> (usize, u64, Vec<String>, Vec<String>) {
        (0, 0, Vec::new(), Vec::new())
    }
    /// Activates dynamic mempool anti-churn hysteresis against incremental fee-bump sorting DoS.
    fn set_mempool_anti_churn(
        &self,
        _min_bump_bps: u32,
        _max_txs_per_sender: Option<usize>,
    ) -> Result<(), String> {
        Ok(())
    }
    /// Clears dynamic mempool anti-churn hysteresis, restoring exact C# baseline.
    fn clear_mempool_anti_churn(&self) -> Result<(), String> {
        Ok(())
    }
    /// Returns the currently active mempool anti-churn minimum fee-bump bps (`0` if inactive).
    fn mempool_anti_churn_bps(&self) -> u32 {
        0
    }
    /// Returns `(micro_bump_total, conflict_replacements_total, active_bump_bps, pending_offenders)`.
    fn fee_escalation_telemetry(&self) -> (u64, u64, u32, Vec<String>) {
        (0, 0, 0, Vec::new())
    }
}

/// P2P threat observation and TTL-leased peer IP quarantine capability.
pub trait NetworkDefenseHost: Send + Sync {
    /// Returns the current P2P connectivity and misbehaving-peer threat plane.
    fn peer_threat_snapshot(
        &self,
        _misbehavior_threshold: i32,
    ) -> crate::ai_agent::perception::P2pThreatPlane {
        crate::ai_agent::perception::P2pThreatPlane::default()
    }
    /// Returns IPs constitutionally protected from AI-initiated bans (seed/trusted peers).
    fn protected_peers(&self) -> Vec<std::net::IpAddr> {
        Vec::new()
    }
    /// Temporarily bans a misbehaving peer IP for `ttl_ms` milliseconds.
    fn quarantine_peer_ip(
        &self,
        _ip: std::net::IpAddr,
        _ttl_ms: u64,
        _reason: &str,
    ) -> Result<(), String> {
        Ok(())
    }
    /// Releases a previously banned peer IP.
    fn release_peer_ip(&self, _ip: std::net::IpAddr) -> bool {
        false
    }
    /// Triggers immediate persistence-frontier stall recovery and clears stale peer backoffs.
    fn recover_sync_stall(&self) -> Result<String, String> {
        Ok("noop".to_owned())
    }
    /// Forces DNS seed resolution and fresh outbound dials even with existing connections.
    fn refresh_peer_swarm(&self) -> Result<String, String> {
        Ok("noop".to_owned())
    }
}

/// Default no-op [`NetworkDefenseHost`] for tests and standalone runtimes.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopNetworkDefenseHost;

impl NetworkDefenseHost for NoopNetworkDefenseHost {}

/// RPC pressure telemetry and bounded heavy-call concurrency shield capability.
pub trait RpcShieldHost: Send + Sync {
    /// Returns the current RPC pressure plane snapshot.
    fn rpc_pressure_snapshot(&self) -> crate::ai_agent::perception::RpcPressurePlane {
        crate::ai_agent::perception::RpcPressurePlane::default()
    }
    /// Adjusts the effective heavy-RPC concurrency cap (clamped `1..=configured_max`).
    fn set_heavy_rpc_cap(&self, cap: usize) -> Result<usize, String> {
        Ok(cap)
    }
    /// Restores the effective heavy-RPC concurrency cap to its configured maximum.
    fn restore_heavy_rpc_cap(&self) -> Result<usize, String> {
        Ok(1)
    }
    /// Toggles emergency shedding of expensive state-scan RPC methods during overload crises.
    fn set_emergency_shed_expensive(&self, _shed: bool) {}
    /// Temporarily throttles a flooding RPC client IP for `ttl_ms`.
    fn throttle_client_ip(
        &self,
        _ip: std::net::IpAddr,
        _ttl_ms: u64,
        _reason: &str,
    ) -> Result<(), String> {
        Ok(())
    }
    /// Releases a previously throttled RPC client IP.
    fn release_client_ip(&self, _ip: std::net::IpAddr) -> bool {
        false
    }
    /// Sets the dynamic RPC request-cost multiplier (`1..=10`).
    fn set_rate_limit_multiplier(&self, multiplier: u32) -> Result<u32, String> {
        Ok(multiplier.clamp(1, 10))
    }
    /// Restores the dynamic RPC request-cost multiplier to baseline (`1`).
    fn restore_rate_limit_multiplier(&self) -> Result<u32, String> {
        Ok(1)
    }
    /// Returns the current dynamic RPC request-cost multiplier (`1..=10`).
    fn rate_limit_multiplier(&self) -> u32 {
        1
    }
}

/// Default no-op [`RpcShieldHost`] for tests and standalone runtimes.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopRpcShieldHost;

impl RpcShieldHost for NoopRpcShieldHost {}

/// Process resource, disk-space, supervisor-task, and crash-recovery health host.
pub trait ResourceHealthHost: Send + Sync {
    /// Returns live process/disk/task health telemetry.
    fn resource_health_snapshot(&self) -> crate::ai_agent::perception::ResourceHealthPlane {
        crate::ai_agent::perception::ResourceHealthPlane::default()
    }
    /// Returns live supervised task statuses as JSON for SRE reporting.
    fn task_supervisor_status(&self) -> Vec<serde_json::Value> {
        Vec::new()
    }
    /// Performs safe disk hygiene (pruning old diagnostic snapshots/temp files).
    fn perform_disk_hygiene(&self) -> Result<u64, String> {
        Ok(0)
    }
}

/// Default no-op [`ResourceHealthHost`] for tests and standalone runtimes.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopResourceHealthHost;

impl ResourceHealthHost for NoopResourceHealthHost {}

/// Consensus liveness and safe restart capability injected into [`AiAgentRuntime`].
pub trait ConsensusHost: Send + Sync {
    /// Returns `true` when an unpersisted local Commit blocks safe restart.
    fn has_unpersisted_commit(&self) -> bool {
        false
    }
    /// Requests a controlled consensus recovery/restart.
    fn recover_consensus(&self) -> Result<(), String> {
        Err("consensus recovery host unavailable".to_owned())
    }
}

/// Default no-op [`ConsensusHost`] for tests and standalone runtimes.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopConsensusHost;

impl ConsensusHost for NoopConsensusHost {}

/// Host capability for registering the node's deterministic execution-observation sink.
pub trait ExecutionObservationHost: Send + Sync {
    /// Registers the bounded channel receiving [`ExecutionObservation`] events.
    fn register_sink(&self, sink: mpsc::Sender<ExecutionObservation>) -> Result<(), String>;
}

/// Host capability for launching the isolated restricted probe controller.
pub trait ProbeHost: Send + Sync {
    /// Validates configuration and starts a probe worker session if restricted probes are enabled.
    fn start(
        &self,
        section: &DiagnosticsSection,
        action_store: Option<&Arc<DurableActionStore>>,
        completions: mpsc::Sender<ProbeCompletion>,
    ) -> anyhow::Result<Option<ProbeSession>>;
}

/// Bundle of reverse-injected host capabilities powering [`AiAgentRuntime`].
#[derive(Clone)]
pub struct RuntimeHost {
    /// Read-only blockchain and peer observation host.
    pub chain: Arc<dyn ChainHost>,
    /// Mempool quarantine and admission-tap host.
    pub mempool: Arc<dyn MempoolHost>,
    /// Transaction execution observation registration host.
    pub execution: Arc<dyn ExecutionObservationHost>,
    /// Restricted probe worker launcher host.
    pub probe: Arc<dyn ProbeHost>,
    /// P2P threat observation and TTL-leased peer IP quarantine host.
    pub network_defense: Arc<dyn NetworkDefenseHost>,
    /// RPC pressure telemetry and adaptive concurrency shield host.
    pub rpc_shield: Arc<dyn RpcShieldHost>,
    /// Process resource, disk-space, and supervised task health host.
    pub resource_health: Arc<dyn ResourceHealthHost>,
    /// Consensus safety-check and controlled recovery host.
    pub consensus: Arc<dyn ConsensusHost>,
}

impl RuntimeHost {
    /// Replaces the network defense host capability on this bundle.
    #[must_use]
    pub fn with_network_defense(mut self, host: Arc<dyn NetworkDefenseHost>) -> Self {
        self.network_defense = host;
        self
    }

    /// Replaces the RPC shield host capability on this bundle.
    #[must_use]
    pub fn with_rpc_shield(mut self, host: Arc<dyn RpcShieldHost>) -> Self {
        self.rpc_shield = host;
        self
    }

    /// Replaces the resource health host capability on this bundle.
    #[must_use]
    pub fn with_resource_health(mut self, host: Arc<dyn ResourceHealthHost>) -> Self {
        self.resource_health = host;
        self
    }

    /// Replaces the consensus host capability on this bundle.
    #[must_use]
    pub fn with_consensus(mut self, host: Arc<dyn ConsensusHost>) -> Self {
        self.consensus = host;
        self
    }
}

impl std::fmt::Debug for RuntimeHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeHost").finish_non_exhaustive()
    }
}

#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub enabled: bool,
    pub evidence_queue_capacity: usize,
    pub event_freshness_ms: u64,
    pub quarantine_ttl_ms: u64,
    pub sender_burst_window_ms: u64,
    pub sender_burst_threshold: usize,
    pub sender_burst_max_quarantined: usize,
    pub rule_version: String,
    pub allow_autonomous_tuning: bool,
    pub policy: OperationalPolicyConfig,
}

impl From<&DiagnosticsSection> for RuntimeConfig {
    fn from(value: &DiagnosticsSection) -> Self {
        Self {
            enabled: value.enabled,
            evidence_queue_capacity: value.evidence_queue_capacity,
            event_freshness_ms: value.event_freshness_ms,
            quarantine_ttl_ms: value.quarantine_ttl_ms,
            sender_burst_window_ms: value.sender_burst_window_ms,
            sender_burst_threshold: value.sender_burst_threshold,
            sender_burst_max_quarantined: value.sender_burst_max_quarantined,
            rule_version: value.rule_version.clone(),
            allow_autonomous_tuning: value.allow_autonomous_tuning,
            policy: OperationalPolicyConfig {
                enabled: value.enabled,
                kill_switch: value.kill_switch,
                observe_only: value.observe_only,
                allow_transaction_quarantine: value.allow_transaction_quarantine,
                allow_consensus_restart: value.allow_consensus_restart,
                allow_peer_quarantine: value.allow_peer_quarantine,
                allow_rpc_shield: value.allow_rpc_shield,
                allow_mempool_fee_tuning: value.allow_mempool_fee_tuning,
                allow_tx_blacklist: value.allow_tx_blacklist,
                allow_self_healing_sre: value.allow_self_healing_sre,
            },
        }
    }
}
