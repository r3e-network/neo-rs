#![allow(unused_imports)]

use super::super::*;
use super::*;
use neo_cryptography::Hex;
use neo_execution::native::AccountState;
use neo_execution::native::NativeContract;
use neo_execution::native::fungible_token::PREFIX_ACCOUNT;
use neo_execution::native::gas_token::GasToken;
use neo_primitives::VerifyResult;
use neo_primitives::codec::BinaryWriter;
use neo_primitives::{UInt160, WitnessScope};
use neo_probe::ai_agent::{
    ActionEvidence, AuditError, AuditEvent, AuthorizerMetadata, ModelProviderSection, ProbeAction,
    ProbeBudget, ProbeBuild, ProbeContext, ProbeJob, ProbeOutcome, ProbeOutcomeStatus,
    ProbeResultValidator, ProbeTransaction, ProviderKind, RunId, RuntimeLimits,
    TrustedLocalDiagnosticsIdentity,
};
use neo_protocol::ProtocolSettings;
use neo_protocol::get_sign_data_vec;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::{Block, Header, Transaction};
use neo_protocol::witness::Witness;
use neo_storage::persistence::{PersistenceDataCache, ReadOnlyStoreGeneric};
use neo_storage::{StorageItem, StorageKey};
use neo_system::state_service::StateServiceSettings;
use neo_system::{TransactionExecutionExceptionCategory, TransactionExecutionStage};
use neo_vm::BinarySerializer;
use neo_vm::{ExecutionEngineLimits, OpCode, VmState};
use neo_wallets::KeyPair;
use num_bigint::BigInt;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicUsize;
use std::thread;
use tempfile::TempDir;

#[tokio::test]
async fn receiver_rejects_tampered_authority_and_tip_context() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let runtime =
        AiAgentRuntime::new(&section("receiver-validation"), system.clone()).expect("runtime");

    let item = EvidenceItem::new(
        "tampered-record",
        EvidenceKind::ChainProgress,
        EvidenceSource::NodeMetrics,
        0,
        BTreeMap::new(),
    )
    .expect("item");
    let mut tampered = EvidenceRecord::new_with_context(
        item,
        EvidenceAuthority::Observation,
        unix_time_ms(),
        None,
        0,
        system.block_hash_at(0).map(|hash| hash.to_string()),
        runtime.inner.config.rule_version.clone(),
    )
    .expect("record");
    tampered.content_hash = "00".repeat(32);
    assert_eq!(
        runtime.try_submit_record(tampered),
        EvidenceSubmitResult::Enqueued
    );

    let external_rule = deterministic_record(&runtime, "external-rule", None, unix_time_ms());
    assert_eq!(
        runtime.try_submit_record(external_rule),
        EvidenceSubmitResult::Enqueued
    );

    let item = EvidenceItem::new(
        "wrong-tip",
        EvidenceKind::ChainProgress,
        EvidenceSource::NodeMetrics,
        0,
        BTreeMap::new(),
    )
    .expect("item");
    let wrong_tip = EvidenceRecord::new_with_context(
        item,
        EvidenceAuthority::Observation,
        unix_time_ms(),
        None,
        0,
        Some(UInt256::from([0x7f; 32]).to_string()),
        runtime.inner.config.rule_version.clone(),
    )
    .expect("record");
    assert_eq!(
        runtime.try_submit_record(wrong_tip),
        EvidenceSubmitResult::Enqueued
    );

    wait_until(|| runtime.inner.received_events.load(Ordering::Relaxed) >= 3).await;
    {
        let registry = runtime.inner.registry.lock();
        assert!(!registry.records.contains_key("tampered-record"));
        assert!(!registry.records.contains_key("external-rule"));
        assert!(!registry.records.contains_key("wrong-tip"));
    }
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn model_claim_and_wrong_hash_cannot_authorize_action() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let config = section("model-reject");
    let runtime = AiAgentRuntime::new(&config, system.clone()).expect("runtime");
    let hash = UInt256::from([0x31; 32]).to_string();
    runtime.try_export(
        EvidenceKind::TransactionValidation,
        EvidenceSource::NodeRuntime,
        0,
        BTreeMap::from([
            ("transaction_hash".to_string(), json!(hash)),
            ("validation_result".to_string(), json!("invalid")),
            ("deterministic".to_string(), json!(true)),
        ]),
    );
    let record = wait_for_transaction_finding(&runtime, &hash).await;
    let mut forged = request(
        OperationalAction::QuarantineTransaction,
        Some(hash),
        &record,
    );
    forged.evidence[0].authority = EvidenceAuthority::Model;
    assert_eq!(
        runtime.apply_action(forged).await,
        ActionResult::Rejected(OperationalDecision::InvalidEvidence)
    );
    let mut wrong_hash = request(OperationalAction::IncreaseSampling, None, &record);
    wrong_hash.evidence[0].content_hash = "00".repeat(32);
    assert_eq!(
        runtime.apply_action(wrong_hash).await,
        ActionResult::Rejected(OperationalDecision::InvalidEvidence)
    );

    let model_item = EvidenceItem::new(
        "model-only",
        EvidenceKind::PeerState,
        EvidenceSource::PeerSnapshot,
        0,
        BTreeMap::new(),
    )
    .expect("model item");
    let model_record = EvidenceRecord::new(
        model_item,
        EvidenceAuthority::Model,
        unix_time_ms(),
        None,
        runtime.inner.config.rule_version.clone(),
    )
    .expect("model record");
    runtime.inner.registry.lock().insert(model_record.clone());
    assert_eq!(
        runtime
            .apply_action(request(
                OperationalAction::IncreaseSampling,
                None,
                &model_record,
            ))
            .await,
        ActionResult::Rejected(OperationalDecision::MissingDeterministicEvidence)
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn model_transaction_execution_cannot_trigger_action_or_candidate() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let config = section("model-execution-reject");
    let runtime =
        AiAgentRuntime::with_audit(&config, system.clone(), Arc::new(MemoryAuditLog::default()))
            .expect("runtime");
    runtime.configure_mempool(&config).expect("mempool config");
    let hash = UInt256::from([0x32; 32]);
    let item = EvidenceItem::new(
        "malicious-model-execution",
        EvidenceKind::TransactionExecution,
        EvidenceSource::NodeRuntime,
        0,
        BTreeMap::from([
            ("transaction_hash".to_string(), json!(hash.to_string())),
            ("block_height".to_string(), json!(0)),
            (
                "block_hash".to_string(),
                json!(system.block_hash_at(0).map(|tip| tip.to_string())),
            ),
            ("execution_stage".to_string(), json!("application")),
            ("vm_state".to_string(), json!("FAULT")),
            (
                "exception_category".to_string(),
                json!("caught_vm_exception"),
            ),
            ("gas_consumed".to_string(), json!(1)),
            ("schema_version".to_string(), json!(1)),
            ("rule_version".to_string(), json!(config.rule_version)),
            ("default_disposition".to_string(), json!("observe_only")),
        ]),
    )
    .expect("model item");
    let record = EvidenceRecord::new_with_context(
        item,
        EvidenceAuthority::Model,
        unix_time_ms(),
        Some(hash.to_string()),
        0,
        system.block_hash_at(0).map(|tip| tip.to_string()),
        runtime.inner.config.rule_version.clone(),
    )
    .expect("model record");

    assert_eq!(
        runtime.try_submit_record(record),
        EvidenceSubmitResult::Enqueued
    );
    wait_until(|| runtime.inner.received_events.load(Ordering::Relaxed) >= 1).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    assert!(runtime.transaction_finding(&hash.to_string()).is_none());
    assert!(
        !system
            .mempool()
            .lock()
            .is_quarantined(&hash, unix_time_ms())
    );
    let audit = runtime.audit_snapshot().await;
    assert!(audit.iter().any(|event| {
        event.kind == AuditEventKind::DiagnosisRejected
            && event.outcome_code == "model_authority_rejected"
    }));
    assert!(
        !audit
            .iter()
            .any(|event| event.kind == AuditEventKind::OperationalActionExecuted)
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stale_evidence_is_rejected_before_action() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let mut config = section("stale");
    config.event_freshness_ms = 10;
    let runtime = AiAgentRuntime::new(&config, system.clone()).expect("runtime");
    let record = deterministic_record(
        &runtime,
        "stale-rule",
        None,
        unix_time_ms().saturating_sub(100),
    );
    runtime.inner.registry.lock().insert(record.clone());
    assert_eq!(
        runtime
            .apply_action(request(OperationalAction::IncreaseSampling, None, &record))
            .await,
        ActionResult::Rejected(OperationalDecision::StaleEvidence)
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn deterministic_transaction_evidence_quarantines_and_audits_binding() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let mut config = section("quarantine");
    config.allow_transaction_quarantine = true;
    let runtime = AiAgentRuntime::new(&config, system.clone()).expect("runtime");
    runtime.configure_mempool(&config).expect("mempool config");
    // Quarantine labels only mempool-verified transactions, so seed a
    // genuinely verified transaction (plus filler) and target its hash.
    let (hash, _transaction_bytes) = seed_verified_transactions(&system, 0x42);
    runtime.try_export(
        EvidenceKind::TransactionValidation,
        EvidenceSource::NodeRuntime,
        0,
        BTreeMap::from([
            ("transaction_hash".to_string(), json!(hash.to_string())),
            ("validation_result".to_string(), json!("invalid")),
            ("deterministic".to_string(), json!(true)),
        ]),
    );
    let record = wait_for_transaction_finding(&runtime, &hash.to_string()).await;
    let observed_now = unix_time_ms();
    assert_eq!(
        record.transaction_hash.as_deref(),
        Some(hash.to_string().as_str())
    );
    assert_eq!(record.rule_version, config.rule_version);
    assert!(record.observed_at_unix_ms <= observed_now);
    assert!(observed_now.saturating_sub(record.observed_at_unix_ms) <= config.event_freshness_ms);
    // Plan §43 evidence threshold: the first deterministic failure only
    // records the finding, without quarantine and without any audited
    // operational action.
    assert_eq!(record.item.fields()["action"], "record_only");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !system
            .mempool()
            .lock()
            .is_quarantined(&hash, unix_time_ms())
    );
    assert!(
        !runtime
            .audit_snapshot()
            .await
            .iter()
            .any(|event| event.kind == AuditEventKind::OperationalActionExecuted)
    );
    // The second deterministic failure under the same rule version
    // reaches the quarantine evidence threshold and escalates.
    assert_eq!(
        runtime.try_export(
            EvidenceKind::TransactionValidation,
            EvidenceSource::NodeRuntime,
            0,
            BTreeMap::from([
                ("transaction_hash".to_string(), json!(hash.to_string())),
                ("validation_result".to_string(), json!("invalid")),
                ("deterministic".to_string(), json!(true)),
            ]),
        ),
        EvidenceSubmitResult::Enqueued
    );
    wait_until(|| {
        system
            .mempool()
            .lock()
            .is_quarantined(&hash, unix_time_ms())
    })
    .await;
    let quarantine_finding = transaction_validation_finding_with_action(
        &runtime,
        &hash.to_string(),
        "quarantine_transaction",
    )
    .expect("quarantine finding");
    assert_eq!(
        quarantine_finding.item.fields()["validation_result"],
        "invalid"
    );
    let audit = runtime.audit_snapshot().await;
    let executed = audit
        .iter()
        .rev()
        .find(|event| event.kind == AuditEventKind::OperationalActionExecuted)
        .expect("executed audit");
    assert_eq!(
        executed.target_hash.as_deref(),
        Some(hash.to_string().as_str())
    );
    assert_eq!(
        executed.rule_version.as_deref(),
        Some(config.rule_version.as_str())
    );
    assert_eq!(
        executed.evidence_hashes,
        vec![quarantine_finding.content_hash]
    );

    assert_eq!(
        runtime.try_export(
            EvidenceKind::TransactionValidation,
            EvidenceSource::NodeRuntime,
            0,
            BTreeMap::from([
                ("transaction_hash".to_string(), json!(hash.to_string())),
                ("validation_result".to_string(), json!("succeed")),
                ("deterministic".to_string(), json!(true)),
            ]),
        ),
        EvidenceSubmitResult::Enqueued
    );
    wait_until(|| {
        !system
            .mempool()
            .lock()
            .is_quarantined(&hash, unix_time_ms())
    })
    .await;
    system.shutdown().await.expect("shutdown");
}

#[tokio::test(start_paused = true)]
async fn increase_sampling_reschedules_real_sampler() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let runtime = AiAgentRuntime::with_audit(
        &section("sampling"),
        system.clone(),
        Arc::new(MemoryAuditLog::default()),
    )
    .expect("runtime");
    let ticks = || runtime.inner.sampling_ticks.load(Ordering::Relaxed);
    // Let the sampler arm its original 200 ms timer before changing the interval.
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(ticks(), 0);
    let record = deterministic_record(&runtime, "sampling-rule", None, unix_time_ms());
    runtime.inner.registry.lock().insert(record.clone());
    assert_eq!(
        runtime
            .apply_action(request(OperationalAction::IncreaseSampling, None, &record))
            .await,
        ActionResult::Executed
    );
    assert_eq!(
        runtime.inner.sampling_interval_ms.load(Ordering::Acquire),
        100
    );
    // The first tick must precede the old deadline, and the next tick must
    // also use the shorter period. No wall-clock scheduling margin is needed.
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(ticks(), 1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(ticks(), 2);
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn worker_restart_executes_but_probe_and_consensus_restart_are_rejected() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let runtime = AiAgentRuntime::new(&section("actions"), system.clone()).expect("runtime");
    let record = deterministic_record(&runtime, "worker-rule", None, unix_time_ms());
    runtime.inner.registry.lock().insert(record.clone());
    let task_before = runtime
        .inner
        .worker
        .lock()
        .task
        .as_ref()
        .map(JoinHandle::id)
        .expect("worker supervisor task");
    let generation_before = runtime.inner.worker_generation.load(Ordering::Acquire);
    assert_eq!(
        runtime
            .apply_action(request(OperationalAction::RestartAiWorker, None, &record))
            .await,
        ActionResult::Executed
    );
    let task_after = runtime
        .inner
        .worker
        .lock()
        .task
        .as_ref()
        .map(JoinHandle::id)
        .expect("worker supervisor task");
    assert_eq!(task_before, task_after);
    assert_eq!(
        runtime.inner.worker_generation.load(Ordering::Acquire),
        generation_before + 1
    );
    for action in [
        OperationalAction::StartProbeRequest,
        OperationalAction::RestartConsensus,
    ] {
        assert_eq!(
            runtime.apply_action(request(action, None, &record)).await,
            ActionResult::Unsupported
        );
    }
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn trusted_controller_result_runs_policy_and_persists_completed_action() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let mut config = section("task36-success");
    config.allow_transaction_quarantine = true;
    let (_directory, runtime, store) =
        runtime_with_action_store(&config, system.clone(), Arc::new(MemoryAuditLog::default()));
    runtime.configure_mempool(&config).expect("mempool config");
    let controller_result =
        successful_probe_controller_result(&system, Some(store.as_ref()), 1, &config.rule_version);
    let operation_id = expected_probe_action_id(&runtime, &controller_result);
    assert_eq!(
        runtime.apply_probe_completion(controller_result).await,
        ActionResult::Executed
    );
    assert_eq!(
        store.query(&operation_id).unwrap().unwrap().state,
        ActionState::Completed
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn uncertain_or_outer_binding_mismatch_never_enters_action_chain() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let mut config = section("task36-controller-reject");
    config.allow_transaction_quarantine = true;
    let runtime =
        AiAgentRuntime::with_audit(&config, system.clone(), Arc::new(MemoryAuditLog::default()))
            .expect("runtime");
    let uncertain = ProbeCompletion {
        operation_id: OperationId::new("task36-uncertain").unwrap(),
        run_id: RunId::new("task36-uncertain-run").unwrap(),
        result: None,
    };
    assert_eq!(
        runtime.apply_probe_completion(uncertain).await,
        ActionResult::Rejected(OperationalDecision::InvalidEvidence)
    );
    let mut mismatched = successful_probe_controller_result(&system, None, 2, &config.rule_version);
    mismatched.operation_id = OperationId::new("task36-forged-outer-id").unwrap();
    assert_eq!(
        runtime.apply_probe_completion(mismatched).await,
        ActionResult::Rejected(OperationalDecision::InvalidEvidence)
    );
    assert_eq!(system.mempool().lock().quarantine_count(unix_time_ms()), 0);
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn snapshot_context_or_authorizer_rule_change_is_rejected() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let mut config = section("task36-context-change");
    config.allow_transaction_quarantine = true;
    let runtime =
        AiAgentRuntime::with_audit(&config, system.clone(), Arc::new(MemoryAuditLog::default()))
            .expect("runtime");
    let stale = successful_probe_controller_result(&system, None, 3, &config.rule_version);
    let _ = persist_faulting_block(&system);
    assert_eq!(
        runtime.apply_probe_completion(stale).await,
        ActionResult::Rejected(OperationalDecision::InvalidEvidence)
    );
    let wrong_rule =
        successful_probe_controller_result(&system, None, 4, "forged-authorizer-rule-v1");
    assert_eq!(
        runtime.apply_probe_completion(wrong_rule).await,
        ActionResult::Rejected(OperationalDecision::InvalidEvidence)
    );
    assert_eq!(system.mempool().lock().quarantine_count(unix_time_ms()), 0);
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn pre_effect_audit_failure_has_no_effect_and_persists_rejection() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let mut config = section("task36-pre-audit");
    config.allow_transaction_quarantine = true;
    let (_directory, runtime, store) =
        runtime_with_action_store(&config, system.clone(), Arc::new(FailOnCallAudit::new(1)));
    runtime.configure_mempool(&config).expect("mempool config");
    let controller_result =
        successful_probe_controller_result(&system, Some(store.as_ref()), 5, &config.rule_version);
    let operation_id = expected_probe_action_id(&runtime, &controller_result);
    assert_eq!(
        runtime.apply_probe_completion(controller_result).await,
        ActionResult::Failed
    );
    assert_eq!(
        store.query(&operation_id).unwrap().unwrap().state,
        ActionState::Rejected
    );
    assert_eq!(system.mempool().lock().quarantine_count(unix_time_ms()), 0);
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn post_effect_audit_failure_requires_durable_reconciliation() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let mut config = section("task36-post-audit");
    config.allow_transaction_quarantine = true;
    let (_directory, runtime, store) =
        runtime_with_action_store(&config, system.clone(), Arc::new(FailOnCallAudit::new(2)));
    runtime.configure_mempool(&config).expect("mempool config");
    let controller_result =
        successful_probe_controller_result(&system, Some(store.as_ref()), 6, &config.rule_version);
    let operation_id = expected_probe_action_id(&runtime, &controller_result);
    assert_eq!(
        runtime.apply_probe_completion(controller_result).await,
        ActionResult::Failed
    );
    assert_eq!(
        store.query(&operation_id).unwrap().unwrap().state,
        ActionState::ReconciliationRequired
    );
    assert_eq!(system.mempool().lock().quarantine_count(unix_time_ms()), 1);
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn single_deterministic_validation_failure_records_finding_without_quarantine() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let mut config = section("single-failure-record-only");
    config.allow_transaction_quarantine = true;
    let runtime =
        AiAgentRuntime::with_audit(&config, system.clone(), Arc::new(MemoryAuditLog::default()))
            .expect("runtime");
    runtime.configure_mempool(&config).expect("mempool config");
    let (hash, _transaction_bytes) = seed_verified_transactions(&system, 0x51);
    assert_eq!(
        runtime.try_export(
            EvidenceKind::TransactionValidation,
            EvidenceSource::NodeRuntime,
            0,
            BTreeMap::from([
                ("transaction_hash".to_string(), json!(hash.to_string())),
                ("validation_result".to_string(), json!("invalid")),
                ("deterministic".to_string(), json!(true)),
            ]),
        ),
        EvidenceSubmitResult::Enqueued
    );
    let record = wait_for_transaction_finding(&runtime, &hash.to_string()).await;
    assert_eq!(record.item.fields()["action"], "record_only");
    // A single deterministic failure never escalates to quarantine.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(system.mempool().lock().quarantine_count(unix_time_ms()), 0);
    assert!(
        !system
            .mempool()
            .lock()
            .is_quarantined(&hash, unix_time_ms())
    );
    assert!(
        !runtime
            .audit_snapshot()
            .await
            .iter()
            .any(|event| event.kind == AuditEventKind::OperationalActionExecuted)
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn validation_quarantine_audit_failure_leaves_state_unchanged() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let mut config = section("validation-audit-failure");
    config.allow_transaction_quarantine = true;
    let runtime = AiAgentRuntime::with_audit(&config, system.clone(), Arc::new(FailingAudit))
        .expect("runtime");
    runtime.configure_mempool(&config).expect("mempool config");
    let (hash, _transaction_bytes) = seed_verified_transactions(&system, 0x43);
    for attempt in 0..2 {
        assert_eq!(
            runtime.try_export(
                EvidenceKind::TransactionValidation,
                EvidenceSource::NodeRuntime,
                0,
                BTreeMap::from([
                    ("transaction_hash".to_string(), json!(hash.to_string())),
                    ("validation_result".to_string(), json!("invalid")),
                    ("deterministic".to_string(), json!(true)),
                ]),
            ),
            EvidenceSubmitResult::Enqueued,
            "invalid validation export {attempt}"
        );
    }
    // The evidence threshold is reached, so the quarantine finding is
    // constructed and the audited effect path runs.
    wait_until(|| {
        transaction_validation_finding_with_action(
            &runtime,
            &hash.to_string(),
            "quarantine_transaction",
        )
        .is_some()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    // H-1 regression: the "authorized" pre-effect audit append fails, so
    // the quarantine effect must be refused entirely.
    assert_eq!(system.mempool().lock().quarantine_count(unix_time_ms()), 0);
    assert!(
        !system
            .mempool()
            .lock()
            .is_quarantined(&hash, unix_time_ms())
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn restricted_probe_candidate_triggers_probe_job_submission() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let config = section("probe-candidate-loop");
    let runtime =
        AiAgentRuntime::with_audit(&config, system.clone(), Arc::new(MemoryAuditLog::default()))
            .expect("runtime");
    // Persist the deterministic faulting transaction so its unsigned
    // serialization is retrievable for the probe contract.
    let (_vm_state, _exception, _gas, _block_hash, transaction_hash) =
        persist_faulting_block(&system);
    // The node adapter converts the persisted block's canonical observation
    // on a forwarding task. Let it arrive before injecting the controlled
    // pair so that it cannot interleave between their matching signatures.
    wait_until(|| runtime.inner.received_events.load(Ordering::Relaxed) >= 1).await;
    // Inject a startup-validated restricted probe configuration (with a
    // readable worker executable) as if `start_probe_controller` had
    // passed its fail-closed gates.
    let directory = tempfile::tempdir().expect("probe worker directory");
    let executable = directory.path().join("probe-worker");
    std::fs::write(&executable, b"probe-worker-bytes").expect("probe worker executable");
    let mut probe_config = ProbeControllerConfig::from(&config);
    probe_config.executable = executable;
    *runtime.inner.probe_config.lock() = probe_session_config(&probe_config);
    let observation = execution_observation(&system, transaction_hash);
    assert_eq!(
        runtime.try_export_execution_observation(&observation),
        EvidenceSubmitResult::Enqueued
    );
    wait_until(|| runtime.inner.received_events.load(Ordering::Relaxed) >= 2).await;
    assert_eq!(
        runtime
            .inner
            .probe_submission_attempts
            .load(Ordering::Relaxed),
        0,
        "a single execution observation never yields a probe candidate"
    );
    assert_eq!(
        runtime.try_export_execution_observation(&observation),
        EvidenceSubmitResult::Enqueued
    );
    // H-2 closed loop: the reproducible candidate finding is consumed by
    // a probe job submission attempt.
    wait_until(|| {
        runtime
            .inner
            .probe_submission_attempts
            .load(Ordering::Relaxed)
            >= 1
    })
    .await;
    assert_eq!(runtime.inner.probe_candidates.load(Ordering::Relaxed), 1);
    let submitted = runtime.inner.probe_submission_log.lock().clone();
    assert_eq!(submitted.len(), 1);
    let job = &submitted[0];
    assert_eq!(job.action, ProbeAction::TransactionPreflight);
    assert_eq!(
        job.transaction.transaction_hash,
        Hex::encode(transaction_hash.to_array())
    );
    assert!(!job.transaction.transaction_bytes.is_empty());
    assert_eq!(
        job.authorizer.authority,
        EvidenceAuthority::DeterministicRule
    );
    // No controller exists behind the fail-closed gates: the attempt is
    // recorded as a skip instead of panicking.
    assert_eq!(
        runtime.inner.probe_submission_skips.load(Ordering::Relaxed),
        1
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn audit_append_failure_prevents_quarantine_mutation() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let config = section("audit-failure");
    let runtime = AiAgentRuntime::with_audit(&config, system.clone(), Arc::new(FailingAudit))
        .expect("runtime");
    runtime.configure_mempool(&config).expect("mempool config");
    let hash = UInt256::from([0x55; 32]);
    let record = deterministic_record(
        &runtime,
        "audit-failure-rule",
        Some(hash.to_string()),
        unix_time_ms(),
    );
    runtime.inner.registry.lock().insert(record.clone());
    assert_eq!(
        runtime
            .apply_action(request(
                OperationalAction::QuarantineTransaction,
                Some(hash.to_string()),
                &record,
            ))
            .await,
        ActionResult::Failed
    );
    assert!(
        !system
            .mempool()
            .lock()
            .is_quarantined(&hash, unix_time_ms())
    );
    system.shutdown().await.expect("shutdown");
}
