//! In-memory hosts shared by the runtime tests.

use super::*;
use crate::ai_agent::MemoryAuditLog;

pub(super) struct MockChain {
    pub(super) height: u32,
    pub(super) peers: Option<PeerObservation>,
}

#[async_trait]
impl ChainHost for MockChain {
    fn current_block_index(&self) -> u32 {
        self.height
    }

    fn block_hash_at(&self, height: u32) -> Option<ChainBlockHash> {
        Some(ChainBlockHash {
            display: format!("hash-{height}"),
            canonical: format!("canonical-{height}"),
        })
    }

    async fn peer_observation(&self) -> Option<PeerObservation> {
        self.peers
    }

    fn unsigned_transaction(
        &self,
        _transaction_hash: &str,
        _observed_height: u32,
    ) -> Option<UnsignedTransaction> {
        None
    }
}

/// Mempool that accepts every request without doing anything.
pub(super) struct MockMempool;

impl MempoolHost for MockMempool {
    fn configure(&self, _config: QuarantineConfig, _now_unix_ms: u64) -> Result<(), String> {
        Ok(())
    }

    fn resolve_target(&self, _target: &str, _now_unix_ms: u64) -> Option<String> {
        None
    }

    fn is_quarantined(&self, _transaction_hash: &str, _now_unix_ms: u64) -> bool {
        false
    }

    fn quarantine(&self, _metadata: QuarantineMetadata, _now_unix_ms: u64) -> Result<(), String> {
        Ok(())
    }

    fn release(&self, _transaction_hash: &str) -> bool {
        false
    }

    fn observe_admissions(&self, _observer: Arc<dyn Fn(AdmissionVerdict) + Send + Sync>) {}

    fn quarantine_sender(
        &self,
        _request: SenderQuarantine,
        _now_unix_ms: u64,
    ) -> Result<usize, String> {
        Ok(0)
    }

    fn take_quarantine_expiry_reviews(
        &self,
        _now_unix_ms: u64,
        _limit: usize,
    ) -> Vec<QuarantineExpiryReview> {
        Vec::new()
    }
}

/// Mempool that keeps the installed admission tap and every sender quarantine
/// request, and answers each one with `sender_quarantine_outcome`.
pub(super) struct RecordingMempool {
    pub(super) admission_observer: Mutex<Option<Arc<dyn Fn(AdmissionVerdict) + Send + Sync>>>,
    pub(super) sender_quarantines: Mutex<Vec<SenderQuarantine>>,
    pub(super) sender_quarantine_outcome: Result<usize, String>,
    pub(super) expiry_reviews: Mutex<Vec<QuarantineExpiryReview>>,
    pub(super) blacklisted_targets: Mutex<Vec<String>>,
}

impl Default for RecordingMempool {
    fn default() -> Self {
        Self {
            admission_observer: Mutex::new(None),
            sender_quarantines: Mutex::new(Vec::new()),
            sender_quarantine_outcome: Ok(0),
            expiry_reviews: Mutex::new(Vec::new()),
            blacklisted_targets: Mutex::new(Vec::new()),
        }
    }
}

impl RecordingMempool {
    pub(super) fn sender_quarantines(&self) -> Vec<SenderQuarantine> {
        self.sender_quarantines.lock().clone()
    }

    pub(super) fn blacklisted_targets(&self) -> Vec<String> {
        self.blacklisted_targets.lock().clone()
    }
}

impl MempoolHost for RecordingMempool {
    fn configure(&self, _config: QuarantineConfig, _now_unix_ms: u64) -> Result<(), String> {
        Ok(())
    }

    fn resolve_target(&self, _target: &str, _now_unix_ms: u64) -> Option<String> {
        None
    }

    fn is_quarantined(&self, _transaction_hash: &str, _now_unix_ms: u64) -> bool {
        false
    }

    fn quarantine(&self, _metadata: QuarantineMetadata, _now_unix_ms: u64) -> Result<(), String> {
        Ok(())
    }

    fn release(&self, _transaction_hash: &str) -> bool {
        false
    }

    fn observe_admissions(&self, observer: Arc<dyn Fn(AdmissionVerdict) + Send + Sync>) {
        *self.admission_observer.lock() = Some(observer);
    }

    fn quarantine_sender(
        &self,
        request: SenderQuarantine,
        _now_unix_ms: u64,
    ) -> Result<usize, String> {
        self.sender_quarantines.lock().push(request);
        self.sender_quarantine_outcome.clone()
    }

    fn blacklist_target(
        &self,
        spec: &str,
        _ttl_ms: u64,
        _reason: &str,
        _now_unix_ms: u64,
    ) -> Result<usize, String> {
        self.blacklisted_targets.lock().push(spec.to_owned());
        Ok(1)
    }

    fn take_quarantine_expiry_reviews(
        &self,
        _now_unix_ms: u64,
        limit: usize,
    ) -> Vec<QuarantineExpiryReview> {
        let mut reviews = self.expiry_reviews.lock();
        let count = limit.min(reviews.len());
        reviews.drain(..count).collect()
    }
}

pub(super) struct MockExecution;

impl ExecutionObservationHost for MockExecution {
    fn register_sink(&self, _sink: mpsc::Sender<ExecutionObservation>) -> Result<(), String> {
        Ok(())
    }
}

pub(super) struct MockProbe;

impl ProbeHost for MockProbe {
    fn start(
        &self,
        _section: &DiagnosticsSection,
        _action_store: Option<&Arc<DurableActionStore>>,
        _completions: mpsc::Sender<ProbeCompletion>,
    ) -> anyhow::Result<Option<ProbeSession>> {
        Ok(None)
    }
}

pub(super) fn host_with(
    mempool: Arc<dyn MempoolHost>,
    height: u32,
    peers: Option<PeerObservation>,
) -> RuntimeHost {
    RuntimeHost {
        chain: Arc::new(MockChain { height, peers }),
        mempool,
        execution: Arc::new(MockExecution),
        probe: Arc::new(MockProbe),
        network_defense: Arc::new(crate::ai_agent::NoopNetworkDefenseHost),
        rpc_shield: Arc::new(crate::ai_agent::NoopRpcShieldHost),
        resource_health: Arc::new(crate::ai_agent::NoopResourceHealthHost),
        consensus: Arc::new(crate::ai_agent::NoopConsensusHost),
    }
}

pub(crate) fn host(height: u32, peers: Option<PeerObservation>) -> RuntimeHost {
    host_with(Arc::new(MockMempool), height, peers)
}

pub(crate) fn runtime(section: &DiagnosticsSection, host: RuntimeHost) -> AiAgentRuntime {
    AiAgentRuntime::initialize_with_host(section, host, Arc::new(MemoryAuditLog::default()), None)
        .expect("runtime initializes")
}

pub(crate) fn enabled_section() -> DiagnosticsSection {
    DiagnosticsSection {
        enabled: true,
        ..DiagnosticsSection::default()
    }
}
