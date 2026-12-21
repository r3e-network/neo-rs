use super::*;

use super::worker::SharedModelProvider;
use crate::ai_agent::DetectionResult;

/// Zero-unsafe future wrapper catching poll-time panics inside AI worker/sampler loops.
struct CatchUnwindStep<F> {
    inner: std::pin::Pin<Box<F>>,
}

impl<F: std::future::Future> std::future::Future for CatchUnwindStep<F> {
    type Output = Result<F::Output, String>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.inner.as_mut().poll(cx)
        })) {
            Ok(std::task::Poll::Ready(val)) => std::task::Poll::Ready(Ok(val)),
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Err(payload) => {
                let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_owned()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "non-string panic payload".to_owned()
                };
                std::task::Poll::Ready(Err(crate::ai_agent::redact_secrets_in_text(&msg)))
            }
        }
    }
}

impl AiAgentRuntime {
    #[doc(hidden)]
    pub fn request_worker_restart(&self) {
        if self.inner.config.enabled {
            self.inner.worker_generation.fetch_add(1, Ordering::AcqRel);
            self.inner.worker_restart.notify_one();
        }
    }

    pub(super) fn start_worker_supervisor(
        &self,
        mut receiver: EvidenceReceiver,
        mut execution_receiver: mpsc::Receiver<ExecutionObservation>,
        mut probe_completions: Option<mpsc::Receiver<ProbeCompletion>>,
        mut admission_bursts: mpsc::Receiver<(SenderBurst, u64)>,
        model_provider: Arc<NodeModelProvider>,
    ) -> anyhow::Result<()> {
        let audit = Arc::clone(&self.inner.audit);
        let restart = Arc::clone(&self.inner.worker_restart);
        let weak: Weak<RuntimeInner> = Arc::downgrade(&self.inner);
        // At most one advisory model diagnosis runs at a time.
        let diagnosis_permits = Arc::new(tokio::sync::Semaphore::new(1));
        let task = tokio::spawn(async move {
            let provider = SharedModelProvider(model_provider);
            // The initial worker, every restart and every advisory diagnosis
            // build the diagnostic agent with the same fixed configuration.
            let new_agent = |provider: SharedModelProvider, audit: Arc<dyn AuditLog>| {
                StallDetector::new(StallPolicy::default()).map(|detector| {
                    DiagnosticAgent::new(detector, provider, audit, DiagnosisValidator::new(2), 512)
                })
            };
            let Ok(mut agent) = new_agent(provider.clone(), Arc::clone(&audit)) else {
                return;
            };
            let mut prefer_evidence = true;
            loop {
                let input = match receive_worker_event(
                    &mut receiver,
                    &mut execution_receiver,
                    &mut probe_completions,
                    &mut admission_bursts,
                    &restart,
                    prefer_evidence,
                )
                .await
                {
                    WorkerEvent::Restart => {
                        agent = match new_agent(provider.clone(), Arc::clone(&audit)) {
                            Ok(agent) => agent,
                            Err(_) => return,
                        };
                        continue;
                    }
                    WorkerEvent::ProbeCompletionsClosed => {
                        // The controller is gone; retire this arm instead of
                        // busy-polling a closed receiver.
                        probe_completions = None;
                        continue;
                    }
                    WorkerEvent::Input(input) => input,
                    WorkerEvent::Closed => return,
                };
                prefer_evidence = matches!(&input, WorkerInput::Execution(_));
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let runtime = AiAgentRuntime { inner };
                let step = CatchUnwindStep {
                    inner: Box::pin(async {
                        let record = match input {
                            WorkerInput::Evidence(record) => record,
                            WorkerInput::ProbeCompletion(completion) => {
                                // Real production consumption path: the controller's
                                // bounded non-blocking completion stream reaches the
                                // trusted result policy here, not only from tests.
                                let _ = runtime.apply_probe_completion(completion).await;
                                return;
                            }
                            WorkerInput::AdmissionBurst(burst, observed_at) => {
                                // Same fixed, model-free path as the transaction
                                // validation rule: evidence first, effect only on opt-in.
                                runtime
                                    .inner
                                    .received_events
                                    .fetch_add(1, Ordering::Relaxed);
                                runtime.handle_sender_burst(&burst, observed_at).await;
                                return;
                            }
                            WorkerInput::Execution(observation) => {
                                runtime.observe_toxic_script_fault(&observation).await;
                                let Some(record) =
                                    runtime.execution_observation_record(&observation)
                                else {
                                    return;
                                };
                                record
                            }
                        };
                        runtime
                            .inner
                            .received_events
                            .fetch_add(1, Ordering::Relaxed);
                        if runtime.validate_record(&record, false).is_err() {
                            return;
                        }

                        let item = record.item.clone();
                        let observed_at = record.observed_at_unix_ms;
                        runtime.inner.registry.lock().insert(record.clone());

                        // Model output remains available as advisory evidence, but it must
                        // terminate before any local state update, fixed detector, or action chain.
                        if record.authority == EvidenceAuthority::Model {
                            if runtime
                                .audit_detector_rejection(&record, "model_authority_rejected")
                                .await
                                .is_err()
                            {
                                // The rejection itself stands (model evidence never
                                // proceeds), but the undurable audit append is counted
                                // instead of silently dropped.
                                runtime
                                    .inner
                                    .audit_append_failures
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            return;
                        }
                        if let Some(candidate) = runtime.reproducible_execution_candidate(&record) {
                            runtime.inner.registry.lock().insert(candidate.clone());
                            // Plan §38 closed loop: the candidate finding is consumed
                            // through the controlled probe submission path, not merely
                            // recorded.
                            runtime.handle_restricted_probe_candidate(&candidate);
                        }
                        // Fixed deterministic transaction-validation detector: only
                        // trusted local Observation-authority records reach it (model
                        // records terminated above), and it alone constructs the
                        // transaction-bound deterministic finding for the bounded
                        // local mempool quarantine contract.
                        if item.kind == EvidenceKind::TransactionValidation
                            && record.authority == EvidenceAuthority::Observation
                            && item.source == EvidenceSource::NodeRuntime
                        {
                            runtime.handle_transaction_validation(&record).await;
                        }
                        if item.kind == EvidenceKind::ChainCommit
                            && record.authority == EvidenceAuthority::Observation
                            && item.source == EvidenceSource::NodeRuntime
                        {
                            advance_last_progress(
                                &runtime.inner.last_progress_unix_ms,
                                observed_at,
                            );
                        }

                        if item.kind == EvidenceKind::ConsensusState
                            && record.authority == EvidenceAuthority::Observation
                            && item.source == EvidenceSource::ConsensusSnapshot
                            && let Some(observation) = consensus_observation(&item, observed_at)
                            && let Ok(bundle) = EvidenceBundle::new(
                                observed_at,
                                item.observed_height,
                                vec![item.clone()],
                            )
                        {
                            runtime
                                .inner
                                .analyzed_events
                                .fetch_add(1, Ordering::Relaxed);
                            // The deterministic classification is acted on at once. The
                            // advisory model diagnosis runs on a task of its own, so a
                            // slow or unreachable provider cannot hold back the other
                            // inputs of this worker.
                            if let Ok((detection, evidence_refs, evidence_hashes)) =
                                agent.detect(&observation, &bundle).await
                            {
                                if detection.stall_level().is_some() {
                                    runtime
                                        .apply_stall_detection(
                                            &record,
                                            &item,
                                            observed_at,
                                            &detection,
                                        )
                                        .await;
                                    if let (Ok(permit), Ok(agent)) = (
                                        diagnosis_permits.clone().try_acquire_owned(),
                                        new_agent(provider.clone(), Arc::clone(&audit)),
                                    ) {
                                        let diag_weak = Arc::downgrade(&runtime.inner);
                                        tokio::spawn(async move {
                                            if let Ok(report) = agent
                                                .diagnose(
                                                    &observation,
                                                    &bundle,
                                                    detection,
                                                    evidence_refs,
                                                    evidence_hashes,
                                                )
                                                .await
                                                && let Some(diagnosis) = report.diagnosis
                                                && let Some(inner) = diag_weak.upgrade()
                                            {
                                                let mut ring = inner.recent_diagnoses.lock();
                                                if ring.len()
                                            >= crate::ai_agent::decision::MAX_RECENT_DIAGNOSES
                                        {
                                            ring.pop_front();
                                        }
                                                ring.push_back(diagnosis);
                                            }
                                            drop(permit);
                                        });
                                    }
                                } else {
                                    runtime.restore_sampling_interval(&detection);
                                }
                            }
                        }
                    }),
                };
                if let Err(err) = step.await {
                    runtime.inner.worker_restarts.fetch_add(1, Ordering::AcqRel);
                    tracing::error!(
                        target: "neo::ai_agent",
                        error = %err,
                        "AI worker event handler panicked; continuing with channels intact"
                    );
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        });
        self.inner.worker.lock().task = Some(task);
        Ok(())
    }

    /// Tracks high-gas VM `FAULT` executions grouped by script SHA-256 fingerprint.
    ///
    /// At `>= 3` high-gas faults for the same script inside 60 seconds, emits a
    /// deterministic `ToxicScriptBurst` evidence record and blacklists
    /// `script:<sha256>` when `allow_tx_blacklist` is enabled.
    async fn observe_toxic_script_fault(&self, observation: &ExecutionObservation) {
        const TOXIC_GAS_THRESHOLD: i64 = 5_000_000;
        const TOXIC_STRIKE_THRESHOLD: usize = 3;
        const TOXIC_WINDOW_MS: u64 = 60_000;
        const MAX_TRACKED_SCRIPTS: usize = 512;

        if observation.vm_state != "FAULT" || observation.gas_consumed < TOXIC_GAS_THRESHOLD {
            return;
        }
        let Some(script_hash) = self
            .inner
            .host
            .chain
            .transaction_script_hash(&observation.transaction_hash, observation.block_height)
        else {
            return;
        };
        let now = unix_time_ms();
        let cutoff = now.saturating_sub(TOXIC_WINDOW_MS);
        let triggered = {
            let mut tracker = self.inner.toxic_script_faults.lock();
            if !tracker.contains_key(&script_hash) && tracker.len() >= MAX_TRACKED_SCRIPTS {
                tracker.retain(|_, q| {
                    while q.front().is_some_and(|&t| t <= cutoff) {
                        q.pop_front();
                    }
                    !q.is_empty()
                });
                if tracker.len() >= MAX_TRACKED_SCRIPTS
                    && let Some(oldest) = tracker.keys().next().cloned()
                {
                    tracker.remove(&oldest);
                }
            }
            let q = tracker.entry(script_hash.clone()).or_default();
            while q.front().is_some_and(|&t| t <= cutoff) {
                q.pop_front();
            }
            q.push_back(now);
            if q.len() >= TOXIC_STRIKE_THRESHOLD {
                tracker.remove(&script_hash);
                true
            } else {
                false
            }
        };
        if !triggered {
            return;
        }
        let spec = if script_hash.starts_with("script:") {
            script_hash.clone()
        } else {
            format!("script:{script_hash}")
        };
        let fields = BTreeMap::from([
            ("anomaly".to_string(), json!("toxic_script_burst")),
            ("script_hash".to_string(), json!(script_hash)),
            (
                "transaction_hash".to_string(),
                json!(observation.transaction_hash),
            ),
            ("gas_consumed".to_string(), json!(observation.gas_consumed)),
            (
                "rule_version".to_string(),
                json!(self.inner.config.rule_version),
            ),
        ]);
        let Ok(item) = EvidenceItem::new(
            format!(
                "toxic-script:{now}:{}",
                &script_hash[..script_hash.len().min(16)]
            ),
            EvidenceKind::DetectorFinding,
            EvidenceSource::DeterministicDetector,
            observation.block_height,
            fields,
        ) else {
            return;
        };
        let Ok(record) = EvidenceRecord::new_with_context(
            item,
            EvidenceAuthority::DeterministicRule,
            now,
            None,
            observation.block_height,
            None,
            self.inner.config.rule_version.clone(),
        ) else {
            return;
        };
        self.inner.registry.lock().insert(record.clone());
        let request = action_request(
            OperationalAction::BlacklistTransaction,
            Some(spec.clone()),
            &record,
        );
        if self.inner.config.enabled
            && self.inner.config.policy.allow_tx_blacklist
            && !self.inner.config.policy.observe_only
            && !self.inner.config.policy.kill_switch
        {
            let ttl_ms = self.inner.adaptive_thresholds.lock().default_lease_ttl_ms;
            let applied = self
                .inner
                .host
                .mempool
                .blacklist_target(&spec, ttl_ms, "toxic_script_burst", now)
                .is_ok();
            let _ = self
                .audit_action(
                    &request,
                    std::slice::from_ref(&record),
                    if applied { "executed" } else { "failed" },
                    applied,
                )
                .await;
        } else {
            let _ = self
                .audit_action(&request, std::slice::from_ref(&record), "evaluated", false)
                .await;
        }
    }

    /// Records the deterministic stall finding and requests faster evidence
    /// sampling through the audited action path.
    async fn apply_stall_detection(
        &self,
        record: &EvidenceRecord,
        item: &EvidenceItem,
        observed_at: u64,
        detection: &DetectionResult,
    ) {
        let fields = BTreeMap::from([
            ("parent_evidence_id".to_string(), json!(item.id)),
            ("detection".to_string(), json!(format!("{detection:?}"))),
            (
                "rule_version".to_string(),
                json!(self.inner.config.rule_version),
            ),
            ("action".to_string(), json!("increase_sampling")),
        ]);
        let Ok(finding) = EvidenceItem::new(
            format!("{}:stall-rule", item.id),
            EvidenceKind::DetectorFinding,
            EvidenceSource::DeterministicDetector,
            item.observed_height,
            fields,
        ) else {
            return;
        };
        let Ok(finding_record) = EvidenceRecord::new_with_context(
            finding,
            EvidenceAuthority::DeterministicRule,
            observed_at,
            None,
            record.tip_height,
            record.tip_hash.clone(),
            self.inner.config.rule_version.clone(),
        ) else {
            return;
        };
        self.inner.registry.lock().insert(finding_record.clone());
        let request = action_request(OperationalAction::IncreaseSampling, None, &finding_record);
        let _ = self.apply_action(request).await;
    }

    /// Returns the adaptive sampling interval to its configured base once the
    /// fixed detector sees the chain healthy again. `IncreaseSampling` only
    /// lowers the interval, so without this a single stall would leave the node
    /// at the faster rate until it restarts.
    fn restore_sampling_interval(&self, detection: &DetectionResult) {
        if !matches!(detection, DetectionResult::Healthy { .. }) {
            return;
        }
        let base = self.inner.base_sampling_interval_ms.max(1);
        if self.inner.sampling_interval_ms.swap(base, Ordering::AcqRel) != base {
            self.inner.sampling_changed.notify_one();
        }
    }

    /// Builds a durable audit input with the runtime's shared conventions:
    /// timestamp now, evidence refs/hashes projected from `records`.
    pub(super) fn audit_input(
        &self,
        kind: AuditEventKind,
        observed_height: u32,
        records: &[EvidenceRecord],
        action: Option<String>,
        target_hash: Option<String>,
        rule_version: Option<String>,
        outcome_code: &str,
    ) -> AuditInput {
        AuditInput {
            timestamp_unix_ms: unix_time_ms(),
            kind,
            observed_height,
            evidence_refs: records.iter().map(|record| record.id.clone()).collect(),
            evidence_hashes: records
                .iter()
                .map(|record| record.content_hash.clone())
                .collect(),
            action,
            target_hash,
            rule_version,
            outcome_code: outcome_code.to_owned(),
        }
    }

    /// Builds the audit input for an operational-action entry with the shared
    /// conventions: current chain height, the action label, the request target,
    /// and the first record's rule version (falling back to the configured one).
    pub(super) fn operational_action_input(
        &self,
        request: &OperationalActionRequest,
        records: &[EvidenceRecord],
        kind: AuditEventKind,
        outcome_code: &str,
    ) -> AuditInput {
        self.audit_input(
            kind,
            self.inner.host.chain.current_block_index(),
            records,
            Some(format!("{:?}", request.action)),
            request.target.clone(),
            records
                .first()
                .map(|record| record.rule_version.clone())
                .or_else(|| Some(self.inner.config.rule_version.clone())),
            outcome_code,
        )
    }

    async fn audit_detector_rejection(
        &self,
        record: &EvidenceRecord,
        outcome_code: &str,
    ) -> Result<(), crate::ai_agent::AuditError> {
        self.inner
            .audit
            .append(self.audit_input(
                AuditEventKind::DiagnosisRejected,
                record.observed_height,
                std::slice::from_ref(record),
                None,
                record.transaction_hash.clone(),
                Some(self.inner.config.rule_version.clone()),
                outcome_code,
            ))
            .await
            .map(|_| ())
    }

    pub(super) fn is_quarantined_target(&self, request: &OperationalActionRequest) -> bool {
        request
            .target
            .as_deref()
            .and_then(|target| self.resolve_target_hash(target))
            .is_some_and(|hash| {
                self.inner
                    .host
                    .mempool
                    .is_quarantined(&hash, unix_time_ms())
            })
    }

    pub(super) fn start_sampler(&self) {
        let weak: Weak<RuntimeInner> = Arc::downgrade(&self.inner);
        let task = tokio::spawn(async move {
            loop {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let interval = inner.sampling_interval_ms.load(Ordering::Acquire).max(1);
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(interval)) => {
                        let inner_tick = Arc::clone(&inner);
                        let tick_step = CatchUnwindStep {
                            inner: Box::pin(async move {
                        let inner = inner_tick;
                        inner.sampling_ticks.fetch_add(1, Ordering::Relaxed);
                        let runtime = AiAgentRuntime { inner: Arc::clone(&inner) };
                        let observed_at = unix_time_ms();
                        let height = inner.host.chain.current_block_index();
                        let previous_height = inner
                            .last_observed_local_height
                            .swap(u64::from(height), Ordering::AcqRel);
                        if u64::from(height) > previous_height {
                            advance_last_progress(&inner.last_progress_unix_ms, observed_at);
                        }
                        if let Some(peers) = inner.host.chain.peer_observation().await {
                            inner
                                .observed_peer_count
                                .store(peers.connected_peers, Ordering::Release);
                            inner
                                .observed_peer_height
                                .store(peers.max_peer_height, Ordering::Release);
                            inner
                                .peer_observed_at_unix_ms
                                .store(observed_at, Ordering::Release);
                            inner
                                .peer_observation_available
                                .store(true, Ordering::Release);
                        }
                        let mut fields = BTreeMap::from([
                            ("local_height".to_string(), json!(height)),
                            ("sample_interval_ms".to_string(), json!(interval)),
                            (
                                "last_progress_unix_ms".to_string(),
                                json!(inner.last_progress_unix_ms.load(Ordering::Acquire)),
                            ),
                        ]);
                        if inner.peer_observation_available.load(Ordering::Acquire) {
                            fields.insert(
                                "connected_peers".to_string(),
                                json!(inner.observed_peer_count.load(Ordering::Acquire)),
                            );
                            fields.insert(
                                "max_peer_height".to_string(),
                                json!(inner.observed_peer_height.load(Ordering::Acquire)),
                            );
                            fields.insert(
                                "peer_observed_at_unix_ms".to_string(),
                                json!(inner.peer_observed_at_unix_ms.load(Ordering::Acquire)),
                            );
                        }
                        let _ = runtime.try_export(
                            EvidenceKind::ChainProgress,
                            EvidenceSource::NodeMetrics,
                            height,
                            fields,
                        );
                        // Containment that ended by expiry is as much a part
                        // of the audit trail as containment that began.
                        runtime.drain_quarantine_expiry_reviews().await;
                        if runtime.is_enabled() {
                            let _ = runtime.run_perception_and_defense_tick().await;
                        } else {
                            let _ = runtime.sample_perception().await;
                        }
                            }),
                        };
                        if let Err(err) = tick_step.await {
                            inner.sampler_restarts.fetch_add(1, Ordering::AcqRel);
                            tracing::error!(
                                target: "neo::ai_agent",
                                error = %err,
                                "AI sampler tick panicked; continuing with backoff"
                            );
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                    }
                    () = inner.sampling_changed.notified() => {}
                }
            }
        });
        self.inner.worker.lock().sampler = Some(task);
    }

    pub(crate) async fn audit_action(
        &self,
        request: &OperationalActionRequest,
        records: &[EvidenceRecord],
        outcome: &str,
        executed: bool,
    ) -> Result<(), crate::ai_agent::AuditError> {
        let kind = if executed {
            AuditEventKind::OperationalActionExecuted
        } else {
            AuditEventKind::OperationalActionEvaluated
        };
        self.inner
            .audit
            .append(self.operational_action_input(request, records, kind, outcome))
            .await
            .map(|_| ())
    }

    #[doc(hidden)]
    pub async fn audit_snapshot(&self) -> Vec<crate::ai_agent::AuditEvent> {
        self.inner.audit.snapshot().await.unwrap_or_default()
    }

    /// Finds the first registry record matching `predicate` and clones it.
    fn find_record(&self, predicate: impl Fn(&EvidenceRecord) -> bool) -> Option<EvidenceRecord> {
        self.inner
            .registry
            .lock()
            .records
            .values()
            .find(|record| predicate(record))
            .cloned()
    }

    #[doc(hidden)]
    pub fn transaction_finding(&self, hash: &str) -> Option<EvidenceRecord> {
        self.find_record(|record| {
            record.authority == EvidenceAuthority::DeterministicRule
                && record.transaction_hash.as_deref() == Some(hash)
        })
    }

    #[doc(hidden)]
    pub fn execution_observation(&self, hash: &str) -> Option<EvidenceRecord> {
        self.find_record(|record| {
            record.authority == EvidenceAuthority::Observation
                && record.kind == EvidenceKind::TransactionExecution
                && record.transaction_hash.as_deref() == Some(hash)
        })
    }
}
