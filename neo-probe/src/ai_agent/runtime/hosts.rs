use super::*;
/// Read-only chain and peer state host capability injected into [`AiAgentRuntime`].
#[async_trait]
pub trait ChainHost: Send + Sync {
    /// Returns the current local blockchain tip index.
    fn current_block_index(&self) -> u32;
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
}

/// Default no-op [`RpcShieldHost`] for tests and standalone runtimes.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopRpcShieldHost;

impl RpcShieldHost for NoopRpcShieldHost {}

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
                allow_consensus_restart: false,
                allow_peer_quarantine: value.allow_peer_quarantine,
                allow_rpc_shield: value.allow_rpc_shield,
                allow_mempool_fee_tuning: value.allow_mempool_fee_tuning,
            },
        }
    }
}
