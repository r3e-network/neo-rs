//! Operator-facing runtime surface: status snapshots and on-demand diagnosis.
//!
//! `status()` reports a serializable snapshot of the runtime counters. The
//! model provider never participates in the on-demand path: `diagnose_now()`
//! is one consensus snapshot export plus the fixed deterministic
//! `StallDetector` classification, so an operator-triggered diagnosis cannot
//! reach a model or mutate node state.

use super::*;

use crate::ai_agent::{ConsensusObservation, DetectionResult};
use serde::Serialize;

/// Serializable snapshot of diagnostics runtime health, worker state, and counters.
#[derive(Debug, Clone, Serialize)]
pub struct AiAgentStatusSnapshot {
    /// Unix timestamp in milliseconds when this snapshot was sampled.
    pub reported_at_unix_ms: u64,
    /// Whether diagnostics runtime processing is enabled.
    pub enabled: bool,
    /// Whether operational actions are evaluated and audited without executing effects.
    pub observe_only: bool,
    /// Whether the emergency kill switch has disabled all operational actions.
    pub kill_switch: bool,
    /// Whether the background diagnostic worker task is currently running.
    pub worker_running: bool,
    /// Whether the periodic evidence sampler task is currently running.
    pub sampler_running: bool,
    /// Number of times the worker loop auto-recovered from an internal panic.
    #[serde(default)]
    pub worker_restarts: u64,
    /// Number of times the sampler loop auto-recovered from an internal panic.
    #[serde(default)]
    pub sampler_restarts: u64,
    /// Whether an external advisory model provider is configured.
    pub model_provider_configured: bool,
    /// Current evidence sampling interval in milliseconds.
    pub sampling_interval_ms: u64,
    /// Unix timestamp in milliseconds of the last observed local block height advance.
    pub last_progress_unix_ms: u64,
    /// Latest local block height observed by the runtime.
    pub last_observed_local_height: u64,
    /// Total evidence events received by the background worker.
    pub received_events: u64,
    /// Total evidence events analyzed by the background worker.
    pub analyzed_events: u64,
    /// Total periodic sampling ticks completed.
    pub sampling_ticks: u64,
    /// Counters for the bounded non-blocking evidence ingress queue.
    pub evidence_queue: EvidenceQueueStats,
    /// Whether the latest scheduled peer observation is usable and fresh.
    pub peer_observation_available: bool,
    /// Most recently observed connected peer count.
    pub observed_peer_count: u64,
    /// Highest block height advertised by connected peers in the latest observation.
    pub observed_peer_height: u64,
    /// Unix timestamp in milliseconds of the latest peer observation.
    pub peer_observed_at_unix_ms: u64,
    /// Number of failed audit log append attempts.
    pub audit_append_failures: u64,
    /// Refusals the mempool reported after the sender's witnesses verified.
    pub admission_failures_observed: u64,
    /// Sender bursts handed to the worker.
    pub sender_bursts_detected: u64,
    /// Quarantine episodes that expired and were audited.
    pub quarantine_expiries_audited: u64,
}

/// Bounded evidence ingress queue statistics reported in [`AiAgentStatusSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct EvidenceQueueStats {
    /// Maximum capacity of the bounded evidence channel.
    pub capacity: usize,
    /// Total evidence records successfully enqueued.
    pub enqueued: u64,
    /// Total evidence records dropped because the queue was full.
    pub dropped_full: u64,
    /// Total evidence records dropped because the worker channel had closed.
    pub dropped_closed: u64,
}

/// Read-only sync evidence from the current peer sample. Advertised heights
/// are hints, not an independent measurement of the canonical chain tip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SyncAssessment {
    /// Maximum peer height minus the local height, floored at zero.
    /// Missing when there is no usable peer sample.
    pub peer_gap_blocks: Option<u32>,
    /// Time since observed local progress. Missing on clock regression.
    pub no_progress_ms: Option<u64>,
    /// Machine-readable description of this sample, independent of validator coverage.
    pub reason: &'static str,
    /// Suggested read-only observation to repeat. Never dispatched as an action.
    pub next_check: &'static str,
}

impl SyncAssessment {
    fn from_sample(obs: &ConsensusObservation, peers_available: bool, policy: StallPolicy) -> Self {
        let peer_gap_blocks = obs
            .max_peer_height
            .map(|h| h.saturating_sub(obs.local_height));
        let no_progress_ms = obs
            .observed_at_unix_ms
            .checked_sub(obs.last_progress_unix_ms);
        let (reason, next_check) = match (peer_gap_blocks, no_progress_ms) {
            (_, None) => ("clock_regression", "check_node_clock"),
            (None, _) if !peers_available => ("peer_sample_unavailable", "retry_peer_sample"),
            (None, _) => ("no_connected_peers", "check_peer_connectivity"),
            (Some(0), Some(ms)) if ms >= policy.level1_after_ms => {
                ("no_progress_at_peer_tip", "compare_independent_chain_tip")
            }
            (Some(_), Some(ms)) if ms >= policy.level1_after_ms => {
                ("no_progress_behind_peers", "check_header_and_block_heights")
            }
            (Some(0), _) => ("at_or_above_peer_tip", "observe_next_block"),
            _ => ("behind_peers", "resample_peer_gap"),
        };
        Self {
            peer_gap_blocks,
            no_progress_ms,
            reason,
            next_check,
        }
    }
}

/// Output of an on-demand deterministic diagnosis via [`AiAgentRuntime::diagnose_now`].
#[derive(Debug, Clone, Serialize)]
pub struct DiagnoseNowReport {
    /// Unix timestamp in milliseconds when the diagnosis was performed.
    pub observed_at_unix_ms: u64,
    /// Consensus observation assembled from local height, peer state, and latest context.
    pub observation: ConsensusObservation,
    /// Deterministic stall classification computed by [`StallDetector`].
    pub detection: DetectionResult,
    /// Independent sync evidence, available even on nodes without validator context.
    pub sync: SyncAssessment,
    /// Queue outcome for the exported consensus snapshot ("enqueued",
    /// "dropped_full", "dropped_closed", "invalid", "disabled").
    pub evidence_export: &'static str,
}

impl AiAgentRuntime {
    /// Returns a current perception without consuming the sampler's telemetry
    /// deltas. A snapshot from an earlier tip or clock epoch is not live data.
    #[must_use]
    pub fn fresh_perception(&self) -> Option<crate::ai_agent::NodePerceptionSnapshot> {
        let height = self.inner.host.chain.current_block_index();
        let now = unix_time_ms();
        self.inner
            .latest_perception
            .lock()
            .as_ref()
            .filter(|snapshot| {
                snapshot.chain.local_height == height
                    && is_fresh(
                        snapshot.captured_at_unix_ms,
                        now,
                        self.inner.config.event_freshness_ms,
                    )
            })
            .cloned()
    }

    /// Serializable runtime snapshot for operator reporting.
    pub fn status(&self) -> AiAgentStatusSnapshot {
        let now = unix_time_ms();
        let peers = self.cached_peers_at(now);
        let worker = self.inner.worker.lock();
        let export_stats = self.inner.evidence_ingress.stats();
        AiAgentStatusSnapshot {
            reported_at_unix_ms: now,
            enabled: self.inner.config.enabled,
            observe_only: self.inner.config.policy.observe_only,
            kill_switch: self.inner.config.policy.kill_switch,
            worker_running: worker.task.as_ref().is_some_and(|task| !task.is_finished()),
            sampler_running: worker
                .sampler
                .as_ref()
                .is_some_and(|task| !task.is_finished()),
            worker_restarts: self.inner.worker_restarts.load(Ordering::Acquire),
            sampler_restarts: self.inner.sampler_restarts.load(Ordering::Acquire),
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
            peer_observation_available: peers.is_some(),
            observed_peer_count: peers.map_or(0, |p| u64::from(p.connected_peers)),
            observed_peer_height: peers.and_then(|p| p.max_peer_height).map_or(0, u64::from),
            peer_observed_at_unix_ms: peers.map_or(0, |p| p.observed_at_unix_ms),
            audit_append_failures: self.inner.audit_append_failures.load(Ordering::Acquire),
            admission_failures_observed: self
                .inner
                .admission_failures_observed
                .load(Ordering::Acquire),
            sender_bursts_detected: self.inner.sender_bursts_detected.load(Ordering::Acquire),
            quarantine_expiries_audited: self
                .inner
                .quarantine_expiries_audited
                .load(Ordering::Acquire),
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
        // Sample once. A failed read must never silently reuse the sampler's
        // last connected peers, or mix a count and height from different ticks.
        let peers = self.inner.host.chain.peer_observation().await;
        let local_height = self.inner.host.chain.current_block_index();
        let observed_at = unix_time_ms();
        let peers = peers.and_then(|p| PeerSample::checked(p, observed_at));
        let previous_height = self
            .inner
            .last_observed_local_height
            .load(Ordering::Acquire);
        let mut last_progress = self.inner.last_progress_unix_ms.load(Ordering::Acquire);
        if u64::from(local_height) > previous_height {
            // The scheduled sampler owns its progress clock. A manual check
            // can observe an advance without resetting that clock.
            last_progress = last_progress.max(observed_at);
        }
        let (view_number, active_validators, expected_validators) = self
            .fresh_consensus_context(local_height, observed_at)
            .unwrap_or((0, 0, 0));
        let connected_peers = peers.map_or(0, |p| p.connected_peers);
        let max_peer_height = peers.and_then(|p| p.max_peer_height);
        let network_height = max_peer_height.map(|peer| local_height.max(peer));
        let observation = ConsensusObservation {
            local_height,
            network_height,
            max_peer_height,
            last_progress_unix_ms: last_progress,
            observed_at_unix_ms: observed_at,
            view_number,
            connected_peers,
            active_validators,
            expected_validators,
        };
        let policy = StallPolicy::default();
        let detector = StallDetector::new(policy)
            .map_err(|error| anyhow::anyhow!("invalid stall policy: {error}"))?;
        let detection = detector.detect(&observation);
        let sync = SyncAssessment::from_sample(&observation, peers.is_some(), policy);
        // Export exactly the inputs used for this report. The live consensus
        // exporter reads shared sampler state and would lose this binding.
        let mut fields = BTreeMap::from([
            ("view".to_string(), json!(view_number)),
            ("active_validators".to_string(), json!(active_validators)),
            (
                "expected_validators".to_string(),
                json!(expected_validators),
            ),
            ("local_height".to_string(), json!(local_height)),
            ("last_progress_unix_ms".to_string(), json!(last_progress)),
            ("on_demand".to_string(), json!(true)),
        ]);
        add_peer_evidence(&mut fields, peers, Some(local_height));
        let exported = self.export_consensus_at(local_height, observed_at, fields);
        let evidence_export = match exported {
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
            sync,
            evidence_export,
        })
    }

    /// Only live evidence for this tip may supply a validator view. A manual
    /// report cannot grant its own observation another freshness window.
    pub(crate) fn fresh_consensus_context(&self, height: u32, now: u64) -> Option<(u32, u16, u16)> {
        let registry = self.inner.registry.lock();
        let field_u16 = |fields: &BTreeMap<String, Value>, name: &str| {
            u16::try_from(fields.get(name).and_then(Value::as_u64)?).ok()
        };
        registry
            .records
            .values()
            .filter(|record| {
                record.kind == EvidenceKind::ConsensusState
                    && record.authority == EvidenceAuthority::Observation
                    && record.source == EvidenceSource::ConsensusSnapshot
                    && !is_on_demand(&record.item)
                    && record.observed_height == height
                    && is_fresh(
                        record.observed_at_unix_ms,
                        now,
                        self.inner.config.event_freshness_ms,
                    )
            })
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
    use super::test_support::{enabled_section, host, runtime};
    use super::*;
    use crate::ai_agent::{StallLevel, UnknownReason};
    use std::time::Duration;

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
        section.model_provider = Some(crate::ai_agent::ModelProviderSection {
            kind: crate::ai_agent::ProviderKind::OpenAiCompatible,
            endpoint: url::Url::parse("https://api.example.com/v1").unwrap(),
            model: "diagnostic-model".to_string(),
            credential_env: Some(
                crate::ai_agent::CredentialEnv::new("NEO_TEST_DIAGNOSTICS_TOKEN")
                    .expect("valid env name"),
            ),
            limits: crate::ai_agent::RuntimeLimits::default(),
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

    fn cache_peers(runtime: &AiAgentRuntime, count: u64, height: u64, at: u64) {
        *runtime.inner.peer_sample.lock() = Some((
            PeerObservation {
                connected_peers: count,
                max_peer_height: height,
            },
            at,
        ));
    }

    #[tokio::test]
    async fn live_snapshot_rejects_mismatched_or_malformed_signing_height() {
        let runtime = runtime(&enabled_section(), host(10, None));
        let mut fields = BTreeMap::from([
            ("view".to_string(), json!(2)),
            ("active_validators".to_string(), json!(4)),
            ("expected_validators".to_string(), json!(7)),
        ]);
        for height in [
            json!(10),
            json!(12),
            json!(-1),
            json!(11.0),
            json!("11"),
            json!(null),
            json!(u64::MAX),
        ] {
            fields.insert("signing_height".to_string(), height);
            assert_eq!(
                runtime.try_export_consensus_snapshot(fields.clone()),
                EvidenceSubmitResult::Invalid,
                "{fields:?}"
            );
        }
        assert_eq!(runtime.status().evidence_queue.enqueued, 0);

        fields.insert("signing_height".to_string(), json!(11));
        assert_eq!(
            runtime.try_export_consensus_snapshot(fields),
            EvidenceSubmitResult::Enqueued
        );
        wait_for_consensus_record(&runtime).await;
        assert_eq!(
            runtime.fresh_consensus_context(10, unix_time_ms()),
            Some((2, 4, 7))
        );
        let registry = runtime.inner.registry.lock();
        let record = registry
            .records
            .values()
            .find(|record| record.kind == EvidenceKind::ConsensusState)
            .unwrap();
        assert_eq!(record.item.fields()["signing_height"], 11);
        assert_eq!(record.item.fields()["local_height"], 10);
    }

    #[tokio::test]
    async fn live_snapshot_signing_height_checks_overflow_only_when_present() {
        let fields = |height| BTreeMap::from([("signing_height".to_string(), height)]);
        let penultimate = runtime(&enabled_section(), host(u32::MAX - 1, None));
        assert_eq!(
            penultimate.try_export_consensus_snapshot(fields(json!(u32::MAX))),
            EvidenceSubmitResult::Enqueued
        );
        let last = runtime(&enabled_section(), host(u32::MAX, None));
        for height in [
            json!(0),
            json!(u32::MAX),
            json!(u64::from(u32::MAX) + 1),
            json!(null),
        ] {
            assert_eq!(
                last.try_export_consensus_snapshot(fields(height)),
                EvidenceSubmitResult::Invalid
            );
        }
        assert_eq!(last.status().evidence_queue.enqueued, 0);
        assert_eq!(
            last.try_export_consensus_snapshot(BTreeMap::new()),
            EvidenceSubmitResult::Enqueued
        );
    }

    #[tokio::test]
    async fn live_snapshot_requires_fresh_connected_peers() {
        let now = unix_time_ms();
        let ttl = enabled_section().event_freshness_ms;
        let cached = runtime(&enabled_section(), host(10, None));
        cache_peers(&cached, 1, u64::from(u32::MAX), now);
        assert_eq!(
            cached.cached_peers_at(now + ttl).unwrap().max_peer_height,
            Some(u32::MAX)
        );
        assert!(cached.cached_peers_at(now + ttl + 1).is_none());
        assert!(cached.cached_peers_at(now - 1).is_none());
        for (count, height, at, available) in [
            (2, 14, now - ttl - 1, false),
            (2, 14, now + ttl, false),
            (0, 14, now, true),
            (1, u64::MAX, now, false),
        ] {
            let runtime = runtime(&enabled_section(), host(10, None));
            cache_peers(&runtime, count, height, at);
            let fields = BTreeMap::from([
                ("active_validators".to_string(), json!(7)),
                ("expected_validators".to_string(), json!(7)),
                ("connected_peers".to_string(), json!(100)),
                ("network_height".to_string(), json!(99)),
                ("max_peer_height".to_string(), json!(99)),
            ]);
            assert_eq!(
                runtime.try_export_consensus_snapshot(fields),
                EvidenceSubmitResult::Enqueued
            );
            wait_for_consensus_record(&runtime).await;
            let registry = runtime.inner.registry.lock();
            let record = registry
                .records
                .values()
                .find(|r| r.kind == EvidenceKind::ConsensusState)
                .unwrap();
            let fields = record.item.fields();
            assert_eq!(
                fields["peer_observation_available"], available,
                "{fields:?}"
            );
            assert!(!fields.contains_key("network_height"), "{fields:?}");
            assert!(!fields.contains_key("max_peer_height"), "{fields:?}");
            assert_eq!(
                fields.get("connected_peers"),
                available.then_some(json!(0)).as_ref()
            );
            let observation =
                consensus_observation(&record.item, record.observed_at_unix_ms).unwrap();
            assert!(matches!(
                StallDetector::new(StallPolicy::default())
                    .unwrap()
                    .detect(&observation),
                DetectionResult::Unknown { .. }
            ));
            assert_eq!(runtime.status().peer_observation_available, available);
        }
    }

    #[tokio::test]
    async fn perception_measures_queued_evidence_instead_of_lifetime_exports() {
        let mut config = enabled_section();
        config.evidence_queue_capacity = 2;
        let runtime = runtime(&config, host(10, None));
        assert_eq!(
            runtime.try_export(
                EvidenceKind::ChainProgress,
                EvidenceSource::NodeMetrics,
                10,
                BTreeMap::new(),
            ),
            EvidenceSubmitResult::Enqueued
        );
        assert_eq!(
            runtime
                .sample_perception()
                .await
                .resources
                .evidence_queue_fill_bps,
            5_000
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while runtime.status().received_events == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker consumed non-consensus evidence");
        assert_eq!(
            runtime
                .sample_perception()
                .await
                .resources
                .evidence_queue_fill_bps,
            0
        );
    }

    #[tokio::test]
    async fn failed_sample_cannot_supply_perception_or_progress_evidence() {
        let mut config = enabled_section();
        config.sampling_interval_ms = 20;
        let runtime = runtime(&config, host(10, None));
        cache_peers(&runtime, 2, 100, unix_time_ms());
        let perception = runtime.sample_perception().await;
        assert_eq!(perception.chain.header_lag_blocks, 0);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if runtime
                    .inner
                    .registry
                    .lock()
                    .records
                    .values()
                    .any(|r| r.kind == EvidenceKind::ChainProgress)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("sampler exported progress");
        let registry = runtime.inner.registry.lock();
        let record = registry
            .records
            .values()
            .find(|r| r.kind == EvidenceKind::ChainProgress)
            .unwrap();
        assert!(!record.item.fields().contains_key("max_peer_height"));
        assert!(!runtime.status().peer_observation_available);
    }

    #[tokio::test]
    async fn diagnose_now_does_not_substitute_cached_peers_for_a_failed_sample() {
        let runtime = runtime(&enabled_section(), host(10, None));
        cache_peers(&runtime, 2, 20, unix_time_ms());

        let report = runtime.diagnose_now().await.unwrap();
        assert_eq!(report.observation.network_height, None);
        assert_eq!(report.observation.max_peer_height, None);
        assert_eq!(report.sync.peer_gap_blocks, None);
        assert_eq!(report.sync.reason, "peer_sample_unavailable");
        assert_eq!(report.sync.next_check, "retry_peer_sample");
        assert_eq!(runtime.status().observed_peer_height, 20);
        assert_eq!(
            report.detection,
            DetectionResult::Unknown {
                reason: UnknownReason::MissingNetworkHeight
            }
        );
        wait_for_consensus_record(&runtime).await;
        let registry = runtime.inner.registry.lock();
        let fields = registry
            .records
            .values()
            .find(|record| record.kind == EvidenceKind::ConsensusState)
            .unwrap()
            .item
            .fields();
        assert_eq!(fields["peer_observation_available"], false);
        assert!(!fields.contains_key("network_height"));
    }

    #[tokio::test]
    async fn diagnose_now_distinguishes_disconnected_from_unusable_samples() {
        for (connected_peers, max_peer_height, reason) in [
            (0, 0, "no_connected_peers"),
            (1, u64::MAX, "peer_sample_unavailable"),
            (u64::MAX, 3, "peer_sample_unavailable"),
        ] {
            let runtime = runtime(
                &enabled_section(),
                host(
                    10,
                    Some(PeerObservation {
                        connected_peers,
                        max_peer_height,
                    }),
                ),
            );
            let report = runtime.diagnose_now().await.unwrap();
            assert_eq!(report.sync.reason, reason);
            assert_eq!(report.sync.peer_gap_blocks, None);
            assert_eq!(report.observation.network_height, None);
            assert!(matches!(report.detection, DetectionResult::Unknown { .. }));
        }
    }

    #[tokio::test]
    async fn sync_evidence_separates_peer_gap_from_stall_and_validator_context() {
        let runtime = runtime(
            &enabled_section(),
            host(
                10,
                Some(PeerObservation {
                    connected_peers: 1,
                    max_peer_height: 15,
                }),
            ),
        );
        let mut obs = runtime.diagnose_now().await.unwrap().observation;
        let policy = StallPolicy::default();
        obs.last_progress_unix_ms = 1;
        obs.observed_at_unix_ms = policy.level1_after_ms;
        let sync = SyncAssessment::from_sample(&obs, true, policy);
        assert_eq!(sync.peer_gap_blocks, Some(5));
        assert_eq!(sync.reason, "behind_peers");
        obs.observed_at_unix_ms += 1;
        let sync = SyncAssessment::from_sample(&obs, true, policy);
        assert_eq!(sync.reason, "no_progress_behind_peers");
        assert_eq!(sync.next_check, "check_header_and_block_heights");
        obs.max_peer_height = Some(8);
        obs.observed_at_unix_ms += 1;
        let sync = SyncAssessment::from_sample(&obs, true, policy);
        assert_eq!(sync.peer_gap_blocks, Some(0));
        assert_eq!(sync.reason, "no_progress_at_peer_tip");
        obs.observed_at_unix_ms = 0;
        let sync = SyncAssessment::from_sample(&obs, true, policy);
        assert_eq!(sync.no_progress_ms, None);
        assert_eq!(sync.reason, "clock_regression");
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
        assert_eq!(report.sync.peer_gap_blocks, Some(1));
        assert_eq!(report.sync.reason, "behind_peers");
        assert_eq!(
            serde_json::to_value(&report).unwrap()["sync"]["next_check"],
            "resample_peer_gap"
        );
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
    async fn validator_context_expires_and_cannot_be_refreshed_by_manual_reports() {
        let runtime = runtime(&enabled_section(), host(10, None));
        let at = unix_time_ms();
        let ttl = runtime.inner.config.event_freshness_ms;
        for (manual, view, timestamp) in [(false, 2, at), (true, 9, at + 1)] {
            let fields = BTreeMap::from([
                ("view".to_string(), json!(view)),
                ("active_validators".to_string(), json!(7)),
                ("expected_validators".to_string(), json!(7)),
                ("on_demand".to_string(), json!(manual)),
            ]);
            let record = runtime
                .observation_record(
                    EvidenceKind::ConsensusState,
                    EvidenceSource::ConsensusSnapshot,
                    10,
                    timestamp,
                    fields,
                )
                .unwrap();
            runtime.inner.registry.lock().insert(record);
        }
        assert_eq!(
            runtime.fresh_consensus_context(10, at + ttl),
            Some((2, 7, 7))
        );
        assert_eq!(runtime.fresh_consensus_context(10, at + ttl + 1), None);
        assert_eq!(runtime.fresh_consensus_context(11, at), None);
        assert_eq!(runtime.fresh_consensus_context(10, at - 1), None);
        assert_eq!(
            runtime
                .perception_from_sample(10, at + ttl, None)
                .chain
                .view_number,
            2
        );
        assert_eq!(
            runtime
                .perception_from_sample(10, at + ttl + 1, None)
                .chain
                .view_number,
            0
        );
        assert_eq!(
            runtime
                .perception_from_sample(11, at, None)
                .chain
                .view_number,
            0
        );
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
        // The exported manual diagnosis must remain audit-only even when
        // the worker encounters a stall and a provider is unavailable.
        tokio::time::timeout(Duration::from_secs(2), async {
            while runtime.inner.audit.snapshot().await.unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("worker audited both observations");
        let events = runtime.inner.audit.snapshot().await.unwrap();
        assert_eq!(
            events.iter().map(|e| e.kind).collect::<Vec<_>>(),
            vec![
                AuditEventKind::DetectionCompleted,
                AuditEventKind::DetectionCompleted,
            ]
        );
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
