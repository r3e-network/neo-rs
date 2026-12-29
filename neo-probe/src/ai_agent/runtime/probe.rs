use super::*;
impl AiAgentRuntime {
    /// Consumes a `restricted_probe_candidate` finding through the controlled
    /// probe submission path (plan §38): a probe job is constructed from the
    /// finding and the startup-validated restricted probe configuration, then
    /// offered to the controller's bounded `try_submit`. Every failure mode
    /// (no controller behind the fail-closed gates, unavailable transaction
    /// bytes, full queue, admission cooldown) is recorded and never panics.
    pub(super) fn handle_restricted_probe_candidate(&self, candidate: &EvidenceRecord) {
        self.inner.probe_candidates.fetch_add(1, Ordering::Relaxed);
        let config = self.inner.probe_config.lock().clone();
        let Some(config) = config else {
            // The fail-closed startup gates never validated a restricted
            // probe configuration: record the skip and consume the candidate.
            self.inner
                .probe_submission_skips
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        let Some(job) = self.probe_candidate_job(candidate, &config) else {
            // The transaction bytes are unavailable (for example the block is
            // no longer retrievable): record the skip without panicking.
            self.inner
                .probe_submission_skips
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        self.submit_probe_candidate_job(job);
    }

    /// Builds the controlled probe job for a reproducible-execution finding.
    /// The transaction hash is bound to the finding, the replay context is
    /// the live chain tip, and the budget comes exclusively from the
    /// startup-validated restricted probe configuration.
    fn probe_candidate_job(
        &self,
        candidate: &EvidenceRecord,
        config: &ProbeSessionConfig,
    ) -> Option<ProbeJob> {
        let transaction_hash = candidate.transaction_hash.clone()?;
        let transaction = self
            .inner
            .host
            .chain
            .unsigned_transaction(&transaction_hash, candidate.observed_height)?;
        let height = self.inner.host.chain.current_block_index();
        let tip_hash = self
            .inner
            .host
            .chain
            .block_hash_at(height)
            .map(|hash| hash.canonical)?;
        let now = unix_time_ms();
        let fingerprint = hex_sha256(candidate.id.as_bytes());
        let operation_id =
            OperationId::new(format!("probe-candidate-{}", &fingerprint[..24])).ok()?;
        let run_id = RunId::new(format!("probe-run-{}", &fingerprint[24..40])).ok()?;
        let spec = PROBE_ACTION_CATALOG
            .iter()
            .find(|entry| entry.action == ProbeAction::TransactionPreflight)?;
        // The budget is clamped to the fixed probe contract catalog so the
        // startup-validated configuration can never exceed it.
        let budget = ProbeBudget {
            max_duration_ms: config
                .replay_timeout_ms
                .min(spec.maximum_budget.max_duration_ms),
            max_output_bytes: u64::try_from(config.frame_limit_bytes)
                .unwrap_or(0)
                .min(spec.maximum_budget.max_output_bytes),
            max_observations: spec.maximum_budget.max_observations,
        };
        if !valid_hash(&config.worker_binary_hash) {
            return None;
        }
        ProbeJob::new(
            operation_id,
            run_id,
            ProbeAction::TransactionPreflight,
            ProbeTransaction {
                transaction_hash: transaction.hash_hex,
                transaction_bytes: transaction.bytes,
            },
            ProbeContext {
                observed_height: height,
                tip_hash,
                requested_at_unix_ms: now,
                node_instance_id: "neo-node-local-diagnostics".to_owned(),
            },
            ProbeBuild {
                binary_hash: config.worker_binary_hash.clone(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
            },
            budget,
            AuthorizerMetadata {
                evidence_id: candidate.id.clone(),
                evidence_hash: candidate.content_hash.clone(),
                authority: EvidenceAuthority::DeterministicRule,
                rule_version: candidate.rule_version.clone(),
                authorized_at_unix_ms: now,
            },
        )
        .ok()
    }

    /// Offers a prepared probe job to the controller's bounded submission
    /// queue; every bounded rejection is recorded instead of panicking.
    fn submit_probe_candidate_job(&self, job: ProbeJob) {
        const MAX_PROBE_SUBMISSION_LOG: usize = 256;

        self.inner
            .probe_submission_attempts
            .fetch_add(1, Ordering::Relaxed);
        {
            let mut log = self.inner.probe_submission_log.lock();
            if log.len() >= MAX_PROBE_SUBMISSION_LOG {
                log.pop_front();
            }
            log.push_back(job.clone());
        }
        let Some(control) = &self.inner.probe_controller else {
            // No controller exists behind the fail-closed gates: the prepared
            // job is recorded as a skip and dropped.
            self.inner
                .probe_submission_skips
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        if control.try_submit(job).is_err() {
            // A full queue, admission cooldown, or closed controller is an
            // expected bounded outcome: record it and keep the worker alive.
            self.inner
                .probe_submission_failures
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Accepts only the controller's completed, parent-validated double-replay result.
    pub async fn apply_probe_completion(&self, completion: ProbeCompletion) -> ActionResult {
        let ProbeCompletion {
            operation_id,
            run_id,
            result,
        } = completion;
        let Some(result) = result else {
            return ActionResult::Rejected(OperationalDecision::InvalidEvidence);
        };
        let fields = result.record().item.fields();
        if fields.get("operation_id").and_then(Value::as_str) != Some(operation_id.as_str())
            || fields.get("run_id").and_then(Value::as_str) != Some(run_id.as_str())
        {
            return ActionResult::Rejected(OperationalDecision::InvalidEvidence);
        }
        // The completion must be backed by the controller's durably completed
        // StartProbeRequest operation before any policy may act on it.
        if let Some(store) = &self.inner.action_store
            && !matches!(
                store.query(&operation_id),
                Ok(Some(record))
                    if record.state == ActionState::Completed
                        && record.binding.action == OperationalAction::StartProbeRequest
            )
        {
            return ActionResult::Rejected(OperationalDecision::InvalidEvidence);
        }
        self.apply_probe_result(result).await
    }

    /// Consumes only an opaque parent-validated probe result, applies the fixed rule,
    /// then delegates any optional local quarantine to the ordinary policy/action path.
    async fn apply_probe_result(&self, result: ProbeResult) -> ActionResult {
        let observation = result.record().clone();
        if self.validate_probe_observation(&observation).is_err() {
            return ActionResult::Rejected(OperationalDecision::InvalidEvidence);
        }
        self.inner.registry.lock().insert(observation);
        let finding = match ProbeDeterministicRule.evaluate(&result) {
            Ok(Some(finding))
                if finding.finding() == ProbeRuleFindingKind::TransactionIsolationCandidate =>
            {
                finding
            }
            Ok(_) => {
                return ActionResult::Rejected(OperationalDecision::MissingProbeRuleFinding);
            }
            Err(_) => return ActionResult::Rejected(OperationalDecision::InvalidEvidence),
        };
        let (record, _) = finding.into_parts();
        let Some(target) = record.transaction_hash.clone() else {
            return ActionResult::Rejected(OperationalDecision::EvidenceTargetMismatch);
        };
        self.inner.registry.lock().insert(record.clone());
        let res = self
            .apply_action(action_request(
                OperationalAction::QuarantineTransaction,
                Some(target.clone()),
                &record,
            ))
            .await;
        if matches!(res, ActionResult::Executed)
            && self.inner.config.enabled
            && self.inner.config.policy.allow_tx_blacklist
            && !self.inner.config.policy.observe_only
            && !self.inner.config.policy.kill_switch
        {
            let now = unix_time_ms();
            let ttl_ms = self.inner.adaptive_thresholds.lock().default_lease_ttl_ms;
            let raw = target.strip_prefix("tx:").unwrap_or(&target);
            let canonical = self
                .resolve_target_hash(raw)
                .unwrap_or_else(|| raw.to_string());
            let spec = format!("tx:{canonical}");
            let snapshot = self.sample_perception().await;
            let protected = self.inner.host.network_defense.protected_peers();
            let grant = self.inner.defense_leases.lock().try_grant(
                OperationalAction::BlacklistTransaction,
                Some(spec.clone()),
                crate::ai_agent::defense::DecisionOrigin::DeterministicDetector,
                crate::ai_agent::perception::AnomalyKind::ExecutionFaultSpike,
                vec![record.id.clone()],
                ttl_ms,
                now,
                snapshot.sli,
                snapshot.p2p.connected_peers,
                &protected,
            );
            if let Ok(lease) = grant {
                let effective_ttl = lease.expires_at_unix_ms.saturating_sub(now).max(1);
                if self
                    .inner
                    .host
                    .mempool
                    .blacklist_target(&spec, effective_ttl, "probe_isolation_candidate", now)
                    .is_err()
                {
                    let _ = self
                        .inner
                        .defense_leases
                        .lock()
                        .abort_grant(&lease.lease_id);
                } else {
                    let bl_req = action_request(
                        OperationalAction::BlacklistTransaction,
                        Some(spec),
                        &record,
                    );
                    let _ = self
                        .audit_action(&bl_req, std::slice::from_ref(&record), "executed", true)
                        .await;
                }
            }
        }
        res
    }

    fn validate_probe_observation(
        &self,
        record: &EvidenceRecord,
    ) -> Result<(), OperationalDecision> {
        if record.verify_integrity().is_err()
            || record.authority != EvidenceAuthority::Observation
            || record.kind != EvidenceKind::ProbeResult
            || record.source != EvidenceSource::RestrictedProbe
            || record.rule_version != self.inner.config.rule_version
        {
            return Err(OperationalDecision::InvalidEvidence);
        }
        let fields = record.item.fields();
        if !valid_hash(
            fields
                .get("context_hash")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ) || fields.get("snapshot_height").and_then(Value::as_u64)
            != Some(u64::from(record.tip_height))
            || fields.get("snapshot_root").and_then(Value::as_str) != record.tip_hash.as_deref()
        {
            return Err(OperationalDecision::InvalidEvidence);
        }
        let now = unix_time_ms();
        let current_height = self.inner.host.chain.current_block_index();
        if record.observed_at_unix_ms > now
            || now.saturating_sub(record.observed_at_unix_ms) > self.inner.config.event_freshness_ms
            || record.tip_height != current_height
            || record.observed_height != current_height
            || record.tip_hash.as_deref()
                != self
                    .inner
                    .host
                    .chain
                    .block_hash_at(current_height)
                    .map(|hash| hash.canonical)
                    .as_deref()
        {
            return Err(OperationalDecision::StaleEvidence);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_agent::probe::{
        AuthorizerMetadata, ProbeAction, ProbeBudget, ProbeBuild, ProbeContext, ProbeJob,
        ProbeOutcome, ProbeOutcomeStatus, ProbeResultValidator, ProbeTransaction, RunId,
        TrustedLocalDiagnosticsIdentity,
    };
    use crate::ai_agent::runtime::test_support::{
        MockExecution, MockProbe, enabled_section, runtime,
    };

    struct ProbeChain {
        tip_hash: String,
    }

    #[async_trait]
    impl ChainHost for ProbeChain {
        fn current_block_index(&self) -> u32 {
            7
        }

        fn block_hash_at(&self, height: u32) -> Option<ChainBlockHash> {
            Some(ChainBlockHash {
                display: format!("hash-{height}"),
                canonical: self.tip_hash.clone(),
            })
        }

        async fn peer_observation(&self) -> Option<PeerObservation> {
            None
        }

        fn unsigned_transaction(
            &self,
            _transaction_hash: &str,
            _observed_height: u32,
        ) -> Option<UnsignedTransaction> {
            None
        }
    }

    struct CaptureMempool {
        display_hash: String,
        calls: Mutex<Vec<(String, u64)>>,
    }

    impl MempoolHost for CaptureMempool {
        fn configure(&self, _config: QuarantineConfig, _now_unix_ms: u64) -> Result<(), String> {
            Ok(())
        }

        fn resolve_target(&self, _target: &str, _now_unix_ms: u64) -> Option<String> {
            Some(self.display_hash.clone())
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

        fn observe_admissions(&self, _observer: Arc<dyn Fn(AdmissionVerdict) + Send + Sync>) {}

        fn quarantine_sender(
            &self,
            _request: SenderQuarantine,
            _now_unix_ms: u64,
        ) -> Result<usize, String> {
            Ok(0)
        }

        fn blacklist_target(
            &self,
            spec: &str,
            ttl_ms: u64,
            _reason: &str,
            _now_unix_ms: u64,
        ) -> Result<usize, String> {
            self.calls.lock().push((spec.to_owned(), ttl_ms));
            Ok(1)
        }

        fn take_quarantine_expiry_reviews(
            &self,
            _now_unix_ms: u64,
            _limit: usize,
        ) -> Vec<QuarantineExpiryReview> {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn apply_probe_canonicalizes_target_and_ttl() {
        let mut section = enabled_section();
        section.observe_only = false;
        section.allow_transaction_quarantine = true;
        section.allow_tx_blacklist = true;
        let tip_hash = "ab".repeat(32);
        let display_hash = "cd".repeat(32);
        let mempool = Arc::new(CaptureMempool {
            display_hash: display_hash.clone(),
            calls: Mutex::new(Vec::new()),
        });
        let host = RuntimeHost {
            chain: Arc::new(ProbeChain {
                tip_hash: tip_hash.clone(),
            }),
            mempool: mempool.clone(),
            execution: Arc::new(MockExecution),
            probe: Arc::new(MockProbe),
            network_defense: Arc::new(crate::ai_agent::NoopNetworkDefenseHost),
            rpc_shield: Arc::new(crate::ai_agent::NoopRpcShieldHost),
            resource_health: Arc::new(crate::ai_agent::NoopResourceHealthHost),
            consensus: Arc::new(crate::ai_agent::NoopConsensusHost),
        };
        let rt = runtime(&section, host);
        let raw_ttl = crate::ai_agent::AiConstitution::ABSOLUTE_MAX_LEASE_TTL_MS * 10;
        rt.inner.adaptive_thresholds.lock().default_lease_ttl_ms = raw_ttl;

        let now = unix_time_ms();
        let tx_bytes = b"probe-tx".to_vec();
        let tx_hash = crate::ai_agent::store_files::hex_sha256(&tx_bytes);
        let build = ProbeBuild {
            binary_hash: "bc".repeat(32),
            version: "neo-node-test".to_owned(),
        };
        let job = ProbeJob::new(
            OperationId::new("probe-op-1").unwrap(),
            RunId::new("run-1").unwrap(),
            ProbeAction::TransactionPreflight,
            ProbeTransaction {
                transaction_hash: tx_hash,
                transaction_bytes: tx_bytes,
            },
            ProbeContext {
                observed_height: 7,
                tip_hash,
                requested_at_unix_ms: now.saturating_sub(10),
                node_instance_id: "node-1".to_owned(),
            },
            build.clone(),
            ProbeBudget {
                max_duration_ms: 1_000,
                max_output_bytes: 4_096,
                max_observations: 8,
            },
            AuthorizerMetadata {
                evidence_id: "rule-1".to_owned(),
                evidence_hash: "de".repeat(32),
                authority: EvidenceAuthority::DeterministicRule,
                rule_version: section.rule_version.clone(),
                authorized_at_unix_ms: now.saturating_sub(10),
            },
        )
        .unwrap();
        let outcome = ProbeOutcome {
            schema_version: crate::ai_agent::probe::PROBE_SCHEMA_VERSION,
            operation_id: job.operation_id.clone(),
            run_id: job.run_id.clone(),
            action: job.action,
            job_hash: job.binding_hash().unwrap(),
            reported_authority: EvidenceAuthority::Observation,
            status: ProbeOutcomeStatus::Succeeded,
            started_at_unix_ms: now.saturating_sub(5),
            completed_at_unix_ms: now.saturating_sub(1),
            observations: BTreeMap::from([(
                "preflight".to_owned(),
                json!({
                    "accepted": false,
                    "repeatable": true,
                    "classification": "deterministic_attack_transaction",
                    "vm_state": "HALT",
                }),
            )]),
        };
        let identity = TrustedLocalDiagnosticsIdentity::from_job(&job).unwrap();
        let result = ProbeResultValidator
            .validate_double_replay(&identity, &job, outcome.clone(), outcome, now)
            .unwrap();
        assert_eq!(rt.apply_probe_result(result).await, ActionResult::Executed);
        let calls = mempool.calls.lock().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, format!("tx:{display_hash}"));
        assert!(calls[0].1 > 0);
        assert!(calls[0].1 <= crate::ai_agent::AiConstitution::ABSOLUTE_MAX_LEASE_TTL_MS);
        assert!(calls[0].1 < raw_ttl);
    }
}
