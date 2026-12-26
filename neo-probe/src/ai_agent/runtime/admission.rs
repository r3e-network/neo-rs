//! Producer and consumer of the fixed sender admission-burst rule, and the
//! audit trail of quarantine episodes the mempool ended by expiry.

use super::*;

use super::validation::EffectOutcome;
use crate::ai_agent::admission::{
    SENDER_ADMISSION_BURST_TRIGGER, SenderBurst, is_sender_authorized_failure,
};

/// Bursts waiting for the worker. The detector produces at most sixteen
/// findings per window, so a full queue only means the worker is behind.
pub(super) const ADMISSION_BURST_QUEUE_CAPACITY: usize = 16;
/// Expiry reviews audited per sampler tick.
const EXPIRY_REVIEW_BATCH: usize = 16;
/// Expired hashes attached to one expiry observation.
const MAX_EXPIRY_SAMPLE_HASHES: usize = 8;
const SENDER_FINDING_SUFFIX: &str = ":sender-admission-burst";

impl AiAgentRuntime {
    /// Connects the mempool's admission verdicts to the sender-burst detector.
    ///
    /// The installed closure runs under the mempool lock for every refused
    /// transaction, so it only counts, locks the detector and does a
    /// non-blocking enqueue; it never calls back into the mempool or the chain.
    pub(super) fn install_admission_tap(&self) {
        let weak: Weak<RuntimeInner> = Arc::downgrade(&self.inner);
        self.inner
            .host
            .mempool
            .observe_admissions(Arc::new(move |verdict: AdmissionVerdict| {
                if !is_sender_authorized_failure(verdict.verdict) {
                    return;
                }
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                inner
                    .admission_failures_observed
                    .fetch_add(1, Ordering::Relaxed);
                let now = unix_time_ms();
                let burst = inner.sender_bursts.lock().record(
                    &verdict.sender,
                    &verdict.transaction_hash,
                    verdict.verdict,
                    now,
                );
                if let Some(burst) = burst
                    && inner.admission_burst_ingress.try_send((burst, now)).is_ok()
                {
                    inner.sender_bursts_detected.fetch_add(1, Ordering::Relaxed);
                }
            }));
    }

    /// Records one sender burst as evidence and a deterministic finding, then
    /// asks the mempool to exclude that sender's pooled transactions from local
    /// proposals when the operator enabled effects.
    pub(super) async fn handle_sender_burst(&self, burst: &SenderBurst, observed_at: u64) {
        let rule_version = self.inner.config.rule_version.clone();
        let height = self.inner.host.chain.current_block_index();
        let fields = BTreeMap::from([
            ("trigger".to_string(), json!(SENDER_ADMISSION_BURST_TRIGGER)),
            ("sender".to_string(), json!(burst.sender)),
            (
                "distinct_failures".to_string(),
                json!(burst.distinct_failures),
            ),
            (
                "sample_transaction_hashes".to_string(),
                json!(burst.sample_transaction_hashes),
            ),
            ("rule_version".to_string(), json!(rule_version)),
        ]);
        let Some(observation) = self.observation_record(
            EvidenceKind::QuarantineState,
            EvidenceSource::MempoolPolicy,
            height,
            observed_at,
            fields,
        ) else {
            return;
        };
        if self.validate_record(&observation, false).is_err() {
            return;
        }
        self.inner.registry.lock().insert(observation.clone());
        let finding_fields = BTreeMap::from([
            ("parent_evidence_id".to_string(), json!(observation.id)),
            ("sender".to_string(), json!(burst.sender)),
            (
                "distinct_failures".to_string(),
                json!(burst.distinct_failures),
            ),
            ("rule_version".to_string(), json!(rule_version)),
            (
                "action".to_string(),
                json!("quarantine_sender_transactions"),
            ),
        ]);
        let Ok(finding) = EvidenceItem::new(
            format!("{}{SENDER_FINDING_SUFFIX}", observation.id),
            EvidenceKind::DetectorFinding,
            EvidenceSource::DeterministicDetector,
            observation.observed_height,
            finding_fields,
        ) else {
            return;
        };
        let Ok(finding) = EvidenceRecord::new_with_context(
            finding,
            EvidenceAuthority::DeterministicRule,
            observation.observed_at_unix_ms,
            None,
            observation.tip_height,
            observation.tip_hash.clone(),
            rule_version,
        ) else {
            return;
        };
        self.inner.registry.lock().insert(finding.clone());
        self.apply_sender_burst_finding(&finding, &burst.sender)
            .await;
    }

    async fn maybe_blacklist_sender_burst(&self, finding: &EvidenceRecord, sender: &str) {
        if !(self.inner.config.enabled
            && self.inner.config.policy.enabled
            && self.inner.config.policy.allow_tx_blacklist
            && !self.inner.config.policy.observe_only
            && !self.inner.config.policy.kill_switch)
        {
            return;
        }
        let now = unix_time_ms();
        let ttl_ms = self.inner.adaptive_thresholds.lock().default_lease_ttl_ms;
        let spec = format!("sender:{sender}");
        let snapshot = self.sample_perception().await;
        let protected = self.inner.host.network_defense.protected_peers();
        let grant = self.inner.defense_leases.lock().try_grant(
            OperationalAction::BlacklistTransaction,
            Some(spec.clone()),
            crate::ai_agent::defense::DecisionOrigin::DeterministicDetector,
            crate::ai_agent::perception::AnomalyKind::SenderAdmissionBurst,
            vec![finding.id.clone()],
            ttl_ms,
            now,
            snapshot.sli,
            snapshot.p2p.connected_peers,
            &protected,
        );
        let Ok(lease) = grant else {
            return;
        };
        let effective_ttl_ms = lease.expires_at_unix_ms.saturating_sub(now).max(1);
        let bl_req = action_request(
            OperationalAction::BlacklistTransaction,
            Some(spec.clone()),
            finding,
        );
        if self
            .inner
            .host
            .mempool
            .blacklist_target(&spec, effective_ttl_ms, "sender_admission_burst", now)
            .is_err()
        {
            let _ = self
                .inner
                .defense_leases
                .lock()
                .abort_grant(&lease.lease_id);
            if self
                .audit_action(
                    &bl_req,
                    std::slice::from_ref(finding),
                    "execution_failed",
                    false,
                )
                .await
                .is_err()
            {
                self.inner
                    .audit_append_failures
                    .fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        if self
            .audit_action(&bl_req, std::slice::from_ref(finding), "executed", true)
            .await
            .is_err()
        {
            self.inner
                .audit_append_failures
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    async fn apply_sender_burst_finding(&self, finding: &EvidenceRecord, sender: &str) {
        let decision = sender_quarantine_decision(&self.inner.config.policy);
        let request = action_request(
            OperationalAction::QuarantineTransaction,
            Some(format!("sender:{sender}")),
            finding,
        );
        if decision != OperationalDecision::Execute {
            self.maybe_blacklist_sender_burst(finding, sender).await;
            let outcome = decision_code(decision);
            if self
                .audit_action(&request, std::slice::from_ref(finding), outcome, false)
                .await
                .is_err()
            {
                self.inner
                    .audit_append_failures
                    .fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        self.maybe_blacklist_sender_burst(finding, sender).await;
        let _ = self
            .apply_audited_local_effect(request, std::slice::from_ref(finding), |runtime| {
                let quarantine = SenderQuarantine {
                    sender: sender.to_owned(),
                    limit: runtime.inner.config.sender_burst_max_quarantined,
                    evidence_refs: vec![finding.id.clone()],
                    context: "sender admission burst".to_owned(),
                    rule_version: runtime.inner.config.rule_version.clone(),
                    ttl_ms: runtime.inner.config.quarantine_ttl_ms,
                };
                if runtime
                    .inner
                    .host
                    .mempool
                    .quarantine_sender(quarantine, unix_time_ms())
                    .is_ok_and(|labelled| labelled > 0)
                {
                    EffectOutcome::Applied
                } else {
                    EffectOutcome::Refused
                }
            })
            .await;
    }

    /// Audits the quarantine episodes that expired since the last sampler tick,
    /// so the audit trail shows when a containment ended and not only when it
    /// began.
    pub(super) async fn drain_quarantine_expiry_reviews(&self) {
        let reviews = self
            .inner
            .host
            .mempool
            .take_quarantine_expiry_reviews(unix_time_ms(), EXPIRY_REVIEW_BATCH);
        if reviews.is_empty() {
            return;
        }
        let first = &reviews[0];
        let hashes: Vec<&str> = reviews
            .iter()
            .map(|review| review.transaction_hash.as_str())
            .take(MAX_EXPIRY_SAMPLE_HASHES)
            .collect();
        let fields = BTreeMap::from([
            ("trigger".to_string(), json!("quarantine_expired")),
            ("expired_count".to_string(), json!(reviews.len())),
            ("transaction_hashes".to_string(), json!(hashes)),
            ("rule_version".to_string(), json!(first.rule_version)),
        ]);
        if let Some(record) = self.observation_record(
            EvidenceKind::QuarantineState,
            EvidenceSource::MempoolPolicy,
            self.inner.host.chain.current_block_index(),
            unix_time_ms(),
            fields,
        ) {
            self.inner.registry.lock().insert(record.clone());
            let request = action_request(
                OperationalAction::ReleaseTransaction,
                Some(first.transaction_hash.clone()),
                &record,
            );
            if self
                .audit_action(
                    &request,
                    std::slice::from_ref(&record),
                    "quarantine_expired",
                    false,
                )
                .await
                .is_err()
            {
                self.inner
                    .audit_append_failures
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        self.inner
            .quarantine_expiries_audited
            .fetch_add(reviews.len() as u64, Ordering::Relaxed);
    }
}

/// Policy gate of the sender-burst effect. It follows the order and the
/// decisions of [`OperationalPolicy::evaluate`], which cannot be reused here
/// because it binds a quarantine to one probe finding for one transaction.
fn sender_quarantine_decision(policy: &OperationalPolicyConfig) -> OperationalDecision {
    if !policy.enabled {
        OperationalDecision::Disabled
    } else if policy.kill_switch {
        OperationalDecision::Killed
    } else if !policy.allow_transaction_quarantine {
        OperationalDecision::TransactionQuarantineDisabled
    } else if policy.observe_only {
        OperationalDecision::ObserveOnly
    } else {
        OperationalDecision::Execute
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_agent::runtime::test_support::{
        RecordingMempool, enabled_section, host_with, runtime,
    };

    const SENDER: &str = "0x1111111111111111111111111111111111111111";

    /// Host whose mempool is the recording `mempool`.
    fn hosted(mempool: &Arc<RecordingMempool>) -> RuntimeHost {
        host_with(Arc::clone(mempool) as Arc<dyn MempoolHost>, 7, None)
    }

    fn burst_section(threshold: usize) -> DiagnosticsSection {
        DiagnosticsSection {
            sender_burst_threshold: threshold,
            ..enabled_section()
        }
    }

    fn admission(hash: &str) -> AdmissionVerdict {
        AdmissionVerdict {
            sender: SENDER.to_owned(),
            transaction_hash: hash.to_owned(),
            verdict: "InsufficientFunds",
        }
    }

    /// Reports `count` distinct refusals of `SENDER` through the installed tap.
    fn report(mempool: &RecordingMempool, first: usize, count: usize) {
        let observer = mempool
            .admission_observer
            .lock()
            .clone()
            .expect("admission tap is installed");
        for index in first..first + count {
            let hash = format!("{index:064x}");
            (observer)(admission(&hash));
        }
    }

    async fn wait_for_audit(
        runtime: &AiAgentRuntime,
        predicate: impl Fn(&crate::ai_agent::AuditEvent) -> bool,
    ) {
        for _ in 0..500 {
            if runtime.audit_snapshot().await.iter().any(&predicate) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("audit never recorded the sender burst outcome");
    }

    fn sender_findings(runtime: &AiAgentRuntime) -> Vec<EvidenceRecord> {
        runtime
            .inner
            .registry
            .lock()
            .records
            .values()
            .filter(|record| record.id.ends_with(SENDER_FINDING_SUFFIX))
            .cloned()
            .collect()
    }

    #[tokio::test]
    async fn a_burst_is_evidence_only_while_observe_only_is_set() {
        let mut section = burst_section(2);
        section.allow_transaction_quarantine = true;
        let mempool = Arc::new(RecordingMempool::default());
        let runtime = runtime(&section, hosted(&mempool));

        report(&mempool, 0, 1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(sender_findings(&runtime).is_empty());
        report(&mempool, 1, 1);
        wait_for_audit(&runtime, |event| event.outcome_code == "observe_only").await;

        assert_eq!(runtime.status().admission_failures_observed, 2);
        assert_eq!(runtime.status().sender_bursts_detected, 1);
        let finding = &sender_findings(&runtime)[0];
        assert_eq!(finding.transaction_hash, None);
        assert_eq!(
            finding.item.fields().get("action"),
            Some(&json!("quarantine_sender_transactions"))
        );
        assert!(mempool.sender_quarantines().is_empty());
    }

    #[tokio::test]
    async fn a_burst_quarantines_the_sender_when_effects_are_enabled() {
        let mut section = burst_section(2);
        section.observe_only = false;
        section.allow_transaction_quarantine = true;
        section.sender_burst_max_quarantined = 3;
        let mempool = Arc::new(RecordingMempool {
            sender_quarantine_outcome: Ok(3),
            ..RecordingMempool::default()
        });
        let runtime = runtime(&section, hosted(&mempool));

        report(&mempool, 0, 2);
        wait_for_audit(&runtime, |event| {
            event.kind == AuditEventKind::OperationalActionExecuted
        })
        .await;

        let requests = mempool.sender_quarantines();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].sender, SENDER);
        assert_eq!(requests[0].limit, 3);
        assert_eq!(requests[0].ttl_ms, section.quarantine_ttl_ms);
        assert_eq!(
            requests[0].evidence_refs,
            vec![sender_findings(&runtime)[0].id.clone()]
        );
    }

    #[tokio::test]
    async fn a_burst_needs_the_explicit_quarantine_opt_in() {
        let mut section = burst_section(1);
        section.observe_only = false;
        let mempool = Arc::new(RecordingMempool::default());
        let runtime = runtime(&section, hosted(&mempool));

        report(&mempool, 0, 1);
        wait_for_audit(&runtime, |event| {
            event.outcome_code == "transaction_quarantine_disabled"
        })
        .await;
        assert!(mempool.sender_quarantines().is_empty());
    }

    #[tokio::test]
    async fn the_kill_switch_stops_a_burst_effect() {
        let mut section = burst_section(1);
        section.observe_only = false;
        section.allow_transaction_quarantine = true;
        section.kill_switch = true;
        let mempool = Arc::new(RecordingMempool::default());
        let runtime = runtime(&section, hosted(&mempool));

        report(&mempool, 0, 1);
        wait_for_audit(&runtime, |event| event.outcome_code == "killed").await;
        assert!(mempool.sender_quarantines().is_empty());
    }

    #[tokio::test]
    async fn a_refused_effect_is_audited_as_failed() {
        let mut section = burst_section(1);
        section.observe_only = false;
        section.allow_transaction_quarantine = true;
        let mempool = Arc::new(RecordingMempool::default());
        let runtime = runtime(&section, hosted(&mempool));

        report(&mempool, 0, 1);
        wait_for_audit(&runtime, |event| event.outcome_code == "failed").await;
        assert_eq!(mempool.sender_quarantines().len(), 1);
    }

    #[tokio::test]
    async fn a_zero_threshold_installs_no_admission_tap() {
        let mempool = Arc::new(RecordingMempool::default());
        let _ = runtime(&burst_section(0), hosted(&mempool));
        assert!(mempool.admission_observer.lock().is_none());
    }

    #[tokio::test]
    async fn expired_quarantine_episodes_reach_the_audit_trail() {
        let mempool = Arc::new(RecordingMempool {
            expiry_reviews: Mutex::new(vec![QuarantineExpiryReview {
                transaction_hash: "cc".to_owned(),
                rule_version: "node-diagnostics-v1".to_owned(),
            }]),
            ..RecordingMempool::default()
        });
        let runtime = runtime(&enabled_section(), hosted(&mempool));

        runtime.drain_quarantine_expiry_reviews().await;
        assert_eq!(runtime.status().quarantine_expiries_audited, 1);
        let audit = runtime.audit_snapshot().await;
        assert!(audit.iter().any(|event| {
            event.outcome_code == "quarantine_expired"
                && event.target_hash.as_deref() == Some("cc")
                && event.evidence_refs.len() == 1
        }));
        runtime.drain_quarantine_expiry_reviews().await;
        assert_eq!(runtime.status().quarantine_expiries_audited, 1);
    }

    #[tokio::test]
    async fn sender_burst_blacklist_requires_policy_enabled_and_acquires_lease() {
        let mut section = burst_section(1);
        section.observe_only = false;
        section.allow_tx_blacklist = true;
        section.allow_transaction_quarantine = false;
        let mempool = Arc::new(RecordingMempool::default());
        let rt = runtime(&section, hosted(&mempool));

        report(&mempool, 0, 1);
        wait_for_audit(&rt, |event| {
            event.action.as_deref() == Some("BlacklistTransaction")
                && event.outcome_code == "executed"
        })
        .await;
        assert_eq!(
            mempool.blacklisted_targets(),
            vec![format!("sender:{SENDER}")]
        );
        assert_eq!(rt.inner.defense_leases.lock().active_leases().len(), 1);

        // When observe_only or kill_switch is set, blacklisting must not mutate mempool or grant leases.
        let mut observe_section = burst_section(1);
        observe_section.observe_only = true;
        observe_section.allow_tx_blacklist = true;
        observe_section.allow_transaction_quarantine = true;
        let mempool_obs = Arc::new(RecordingMempool::default());
        let rt_obs = runtime(&observe_section, hosted(&mempool_obs));
        report(&mempool_obs, 10, 1);
        wait_for_audit(&rt_obs, |event| event.outcome_code == "observe_only").await;
        assert!(mempool_obs.blacklisted_targets().is_empty());
        assert!(
            rt_obs
                .inner
                .defense_leases
                .lock()
                .active_leases()
                .is_empty()
        );

        let mut disabled_section = burst_section(1);
        disabled_section.enabled = false;
        disabled_section.observe_only = false;
        disabled_section.allow_tx_blacklist = true;
        disabled_section.allow_transaction_quarantine = false;
        let mempool_disabled = Arc::new(RecordingMempool::default());
        let rt_disabled = runtime(&disabled_section, hosted(&mempool_disabled));
        assert!(
            mempool_disabled.admission_observer.lock().is_none(),
            "disabled diagnostics section must not install admission tap"
        );
        // Directly exercise `apply_sender_burst_finding` with `policy.enabled == false`
        // to prove blacklisting honors `policy.enabled` as well as `config.enabled`.
        let sample_finding = sender_findings(&rt)[0].clone();
        rt_disabled
            .apply_sender_burst_finding(&sample_finding, SENDER)
            .await;
        assert!(mempool_disabled.blacklisted_targets().is_empty());
        assert!(
            rt_disabled
                .inner
                .defense_leases
                .lock()
                .active_leases()
                .is_empty()
        );
    }
}
