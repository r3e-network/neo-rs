//! Operator-facing runtime surface: status snapshots and on-demand diagnosis.
//!
//! `status()` reports a serializable snapshot of the runtime counters. The
//! model provider never participates in the on-demand path: `diagnose_now()`
//! is one consensus snapshot export plus the fixed deterministic
//! `StallDetector` classification, so an operator-triggered diagnosis cannot
//! reach a model or mutate node state.

use super::*;

use crate::{ConsensusObservation, DetectionResult};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct AiAgentStatusSnapshot {
    pub reported_at_unix_ms: u64,
    pub enabled: bool,
    pub observe_only: bool,
    pub kill_switch: bool,
    pub worker_running: bool,
    pub sampler_running: bool,
    pub model_provider_configured: bool,
    pub sampling_interval_ms: u64,
    pub last_progress_unix_ms: u64,
    pub last_observed_local_height: u64,
    pub received_events: u64,
    pub analyzed_events: u64,
    pub sampling_ticks: u64,
    pub evidence_queue: EvidenceQueueStats,
    pub peer_observation_available: bool,
    pub observed_peer_count: u64,
    pub observed_peer_height: u64,
    pub peer_observed_at_unix_ms: u64,
    pub audit_append_failures: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct EvidenceQueueStats {
    pub capacity: usize,
    pub enqueued: u64,
    pub dropped_full: u64,
    pub dropped_closed: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnoseNowReport {
    pub observed_at_unix_ms: u64,
    pub observation: ConsensusObservation,
    pub detection: DetectionResult,
    /// Queue outcome for the exported consensus snapshot ("enqueued",
    /// "dropped_full", "dropped_closed", "invalid", "disabled").
    pub evidence_export: &'static str,
}

impl AiAgentRuntime {
    /// Serializable runtime snapshot for operator reporting.
    pub fn status(&self) -> AiAgentStatusSnapshot {
        let worker = self.inner.worker.lock();
        let export_stats = self.inner.evidence_ingress.stats();
        AiAgentStatusSnapshot {
            reported_at_unix_ms: unix_time_ms(),
            enabled: self.inner.config.enabled,
            observe_only: self.inner.config.policy.observe_only,
            kill_switch: self.inner.config.policy.kill_switch,
            worker_running: worker.task.as_ref().is_some_and(|task| !task.is_finished()),
            sampler_running: worker
                .sampler
                .as_ref()
                .is_some_and(|task| !task.is_finished()),
            model_provider_configured: self.inner.model_provider_configured,
            sampling_interval_ms: self.inner.sampling_interval_ms.load(Ordering::Acquire),
            last_progress_unix_ms: self.inner.last_progress_unix_ms.load(Ordering::Acquire),
            last_observed_local_height: self
                .inner
                .last_observed_local_height
                .load(Ordering::Acquire),
            received_events: self.inner.received_events.load(Ordering::Acquire),
            analyzed_events: self.inner.analyzed_events.load(Ordering::Acquire),
            sampling_ticks: self.inner.sampling_ticks.load(Ordering::Acquire),
            evidence_queue: EvidenceQueueStats {
                capacity: self.inner.config.evidence_queue_capacity,
                enqueued: export_stats.enqueued,
                dropped_full: export_stats.dropped_full,
                dropped_closed: export_stats.dropped_closed,
            },
            peer_observation_available: self
                .inner
                .peer_observation_available
                .load(Ordering::Acquire),
            observed_peer_count: self.inner.observed_peer_count.load(Ordering::Acquire),
            observed_peer_height: self.inner.observed_peer_height.load(Ordering::Acquire),
            peer_observed_at_unix_ms: self.inner.peer_observed_at_unix_ms.load(Ordering::Acquire),
            audit_append_failures: self.inner.audit_append_failures.load(Ordering::Acquire),
        }
    }

    /// Deterministic on-demand diagnosis: refreshes the local/peer
    /// observation, runs the fixed `StallDetector` once, and exports one
    /// consensus snapshot onto the normal evidence path so the scheduled
    /// worker and audit trail see it. No model call is made.
    pub async fn diagnose_now(&self) -> anyhow::Result<DiagnoseNowReport> {
        if !self.inner.config.enabled {
            anyhow::bail!("on-demand diagnosis requires an enabled diagnostics runtime");
        }
        let observed_at = unix_time_ms();
        let local_height = self.inner.host.chain.current_block_index();
        let previous_height = self
            .inner
            .last_observed_local_height
            .swap(u64::from(local_height), Ordering::AcqRel);
        if u64::from(local_height) > previous_height {
            advance_last_progress(&self.inner.last_progress_unix_ms, observed_at);
        }
        if let Some(peers) = self.inner.host.chain.peer_observation().await {
            self.inner
                .observed_peer_count
                .store(peers.connected_peers, Ordering::Release);
            self.inner
                .observed_peer_height
                .store(peers.max_peer_height, Ordering::Release);
            self.inner
                .peer_observed_at_unix_ms
                .store(observed_at, Ordering::Release);
            self.inner
                .peer_observation_available
                .store(true, Ordering::Release);
        }
        let (view_number, active_validators, expected_validators) =
            self.latest_consensus_context().unwrap_or((0, 0, 0));
        let max_peer_height = self.max_peer_height_u32();
        let network_height = max_peer_height.map(|peer| local_height.max(peer));
        let connected_peers = u32::try_from(self.inner.observed_peer_count.load(Ordering::Acquire))
            .unwrap_or(u32::MAX);
        let observation = ConsensusObservation {
            local_height,
            network_height,
            max_peer_height,
            last_progress_unix_ms: self.inner.last_progress_unix_ms.load(Ordering::Acquire),
            observed_at_unix_ms: observed_at,
            view_number,
            connected_peers,
            active_validators,
            expected_validators,
        };
        let detector = StallDetector::new(StallPolicy::default())
            .map_err(|error| anyhow::anyhow!("invalid stall policy: {error}"))?;
        let detection = detector.detect(&observation);
        let fields = BTreeMap::from([
            ("view".to_string(), json!(view_number)),
            ("active_validators".to_string(), json!(active_validators)),
            (
                "expected_validators".to_string(),
                json!(expected_validators),
            ),
            ("on_demand".to_string(), json!(true)),
        ]);
        let evidence_export = match self.try_export_consensus_snapshot(fields) {
            EvidenceSubmitResult::Enqueued => "enqueued",
            EvidenceSubmitResult::DroppedFull => "dropped_full",
            EvidenceSubmitResult::DroppedClosed => "dropped_closed",
            EvidenceSubmitResult::Disabled => "disabled",
            EvidenceSubmitResult::Invalid => "invalid",
        };
        Ok(DiagnoseNowReport {
            observed_at_unix_ms: observed_at,
            observation,
            detection,
            evidence_export,
        })
    }

    fn max_peer_height_u32(&self) -> Option<u32> {
        if !self
            .inner
            .peer_observation_available
            .load(Ordering::Acquire)
        {
            return None;
        }
        Some(
            u32::try_from(self.inner.observed_peer_height.load(Ordering::Acquire))
                .unwrap_or(u32::MAX),
        )
    }

    /// Latest (view, active, expected validator) triple carried by an
    /// accepted `ConsensusState` evidence record, when one exists.
    fn latest_consensus_context(&self) -> Option<(u32, u16, u16)> {
        let registry = self.inner.registry.lock();
        let field_u16 = |fields: &BTreeMap<String, Value>, name: &str| {
            u16::try_from(fields.get(name).and_then(Value::as_u64)?).ok()
        };
        registry
            .records
            .values()
            .filter(|record| record.kind == EvidenceKind::ConsensusState)
            .max_by_key(|record| (record.observed_at_unix_ms, record.observed_height))
            .and_then(|record| {
                let fields = record.item.fields();
                let view = u32::try_from(fields.get("view").and_then(Value::as_u64)?).ok()?;
                Some((
                    view,
                    field_u16(fields, "active_validators")?,
                    field_u16(fields, "expected_validators")?,
                ))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryAuditLog;
    use crate::{StallLevel, UnknownReason};
    use std::time::Duration;

    struct MockChain {
        height: u32,
        peers: Option<PeerObservation>,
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

    struct MockMempool;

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

        fn quarantine(
            &self,
            _metadata: QuarantineMetadata,
            _now_unix_ms: u64,
        ) -> Result<(), String> {
            Ok(())
        }

        fn release(&self, _transaction_hash: &str) -> bool {
            false
        }
    }

    struct MockExecution;

    impl ExecutionObservationHost for MockExecution {
        fn register_sink(&self, _sink: mpsc::Sender<ExecutionObservation>) -> Result<(), String> {
            Ok(())
        }
    }

    struct MockProbe;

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

    fn host(height: u32, peers: Option<PeerObservation>) -> RuntimeHost {
        RuntimeHost {
            chain: Arc::new(MockChain { height, peers }),
            mempool: Arc::new(MockMempool),
            execution: Arc::new(MockExecution),
            probe: Arc::new(MockProbe),
        }
    }

    fn runtime(section: &DiagnosticsSection, host: RuntimeHost) -> AiAgentRuntime {
        AiAgentRuntime::initialize_with_host(
            section,
            host,
            Arc::new(MemoryAuditLog::default()),
            None,
        )
        .expect("runtime initializes")
    }

    fn enabled_section() -> DiagnosticsSection {
        DiagnosticsSection {
            enabled: true,
            ..DiagnosticsSection::default()
        }
    }

    #[test]
    fn status_snapshot_reports_disabled_defaults() {
        let runtime = runtime(&DiagnosticsSection::default(), host(0, None));
        let snapshot = runtime.status();
        assert!(!snapshot.enabled);
        assert!(snapshot.observe_only);
        assert!(!snapshot.kill_switch);
        assert!(!snapshot.worker_running);
        assert!(!snapshot.sampler_running);
        assert!(!snapshot.model_provider_configured);
        assert_eq!(snapshot.evidence_queue.capacity, 1_024);
        let encoded = serde_json::to_string(&snapshot).expect("snapshot serializes");
        assert!(encoded.contains("\"enabled\":false"));
    }

    #[tokio::test]
    async fn status_snapshot_reports_enabled_workers_and_provider() {
        let mut section = enabled_section();
        section.model_provider = Some(crate::ModelProviderSection {
            kind: crate::ProviderKind::OpenAiCompatible,
            endpoint: url::Url::parse("https://api.example.com/v1").unwrap(),
            model: "diagnostic-model".to_string(),
            credential_env: Some(
                crate::CredentialEnv::new("NEO_TEST_DIAGNOSTICS_TOKEN").expect("valid env name"),
            ),
            limits: crate::RuntimeLimits::default(),
        });
        let runtime = runtime(&section, host(10, None));
        let snapshot = runtime.status();
        assert!(snapshot.enabled);
        assert!(snapshot.worker_running);
        assert!(snapshot.sampler_running);
        assert!(snapshot.model_provider_configured);
        assert_eq!(snapshot.sampling_interval_ms, 1_000);
    }

    #[tokio::test]
    async fn diagnose_now_fails_closed_when_disabled() {
        let runtime = runtime(&DiagnosticsSection::default(), host(10, None));
        assert!(runtime.diagnose_now().await.is_err());
    }

    #[tokio::test]
    async fn diagnose_now_is_unknown_without_validator_context() {
        let runtime = runtime(
            &enabled_section(),
            host(
                10,
                Some(PeerObservation {
                    connected_peers: 3,
                    max_peer_height: 11,
                }),
            ),
        );
        let report = runtime.diagnose_now().await.expect("diagnosis runs");
        assert_eq!(
            report.detection,
            DetectionResult::Unknown {
                reason: UnknownReason::MissingValidatorSet
            }
        );
        assert_eq!(report.observation.connected_peers, 3);
        assert_eq!(report.observation.max_peer_height, Some(11));
        assert_eq!(report.evidence_export, "enqueued");
    }

    async fn wait_for_consensus_record(runtime: &AiAgentRuntime) {
        for _ in 0..200 {
            let has_record = runtime
                .inner
                .registry
                .lock()
                .records
                .values()
                .any(|record| record.kind == EvidenceKind::ConsensusState);
            if has_record {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("worker never accepted the consensus snapshot");
    }

    #[tokio::test]
    async fn diagnose_now_classifies_healthy_with_validator_context() {
        let runtime = runtime(
            &enabled_section(),
            host(
                10,
                Some(PeerObservation {
                    connected_peers: 3,
                    max_peer_height: 11,
                }),
            ),
        );
        let context = BTreeMap::from([
            ("view".to_string(), json!(2)),
            ("active_validators".to_string(), json!(7)),
            ("expected_validators".to_string(), json!(7)),
        ]);
        assert_eq!(
            runtime.try_export_consensus_snapshot(context),
            EvidenceSubmitResult::Enqueued
        );
        wait_for_consensus_record(&runtime).await;
        let report = runtime.diagnose_now().await.expect("diagnosis runs");
        assert_eq!(
            report.detection,
            DetectionResult::Healthy {
                local_height: 10,
                network_height: 11,
            }
        );
        assert_eq!(report.observation.view_number, 2);
        assert_eq!(report.observation.expected_validators, 7);
    }

    #[tokio::test]
    async fn diagnose_now_classifies_stall_after_threshold() {
        let runtime = runtime(
            &enabled_section(),
            host(
                10,
                Some(PeerObservation {
                    connected_peers: 3,
                    max_peer_height: 10,
                }),
            ),
        );
        let context = BTreeMap::from([
            ("view".to_string(), json!(2)),
            ("active_validators".to_string(), json!(7)),
            ("expected_validators".to_string(), json!(7)),
        ]);
        assert_eq!(
            runtime.try_export_consensus_snapshot(context),
            EvidenceSubmitResult::Enqueued
        );
        wait_for_consensus_record(&runtime).await;
        let stale = unix_time_ms().saturating_sub(90_000);
        runtime
            .inner
            .last_progress_unix_ms
            .store(stale, Ordering::Release);
        let report = runtime.diagnose_now().await.expect("diagnosis runs");
        match report.detection {
            DetectionResult::Stalled {
                level: StallLevel::Level2,
                local_height,
                network_height,
                no_progress_ms,
            } => {
                assert_eq!(local_height, 10);
                assert_eq!(network_height, 10);
                assert!(no_progress_ms >= 90_000);
            }
            other => panic!("expected a level-2 stall, got {other:?}"),
        }
        assert!(serde_json::to_string(&report).is_ok());
    }

    #[tokio::test]
    async fn diagnose_now_report_is_serializable_without_secrets() {
        let runtime = runtime(&enabled_section(), host(10, None));
        let report = runtime.diagnose_now().await.expect("diagnosis runs");
        let encoded = serde_json::to_string(&report).expect("report serializes");
        assert!(encoded.contains("\"detection\""));
        assert!(encoded.contains("\"evidence_export\":\"enqueued\""));
    }
}
