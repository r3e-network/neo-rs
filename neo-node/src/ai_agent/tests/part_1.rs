#![allow(unused_imports)]

use super::super::*;
use super::*;
use neo_cryptography::Hex;
use neo_execution::native::AccountState;
use neo_execution::native::NativeContract;
use neo_execution::native::fungible_token::PREFIX_ACCOUNT;
use neo_execution::native::gas_token::GasToken;
use neo_node::probe::ai_agent::{
    ActionEvidence, AuditError, AuditEvent, AuthorizerMetadata, ModelProviderSection, ProbeAction,
    ProbeBudget, ProbeBuild, ProbeContext, ProbeJob, ProbeOutcome, ProbeOutcomeStatus,
    ProbeResultValidator, ProbeTransaction, ProviderKind, RunId, RuntimeLimits,
    TrustedLocalDiagnosticsIdentity,
};
use neo_primitives::VerifyResult;
use neo_primitives::codec::BinaryWriter;
use neo_primitives::{UInt160, WitnessScope};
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

#[test]
fn delayed_progress_signal_cannot_regress_last_progress_time() {
    let last_progress = AtomicU64::new(1_000);
    advance_last_progress(&last_progress, 2_000);
    advance_last_progress(&last_progress, 1_500);
    assert_eq!(last_progress.load(Ordering::Acquire), 2_000);
}

#[tokio::test]
async fn fair_receiver_alternates_when_both_bounded_queues_stay_busy() {
    let (exporter, mut evidence_receiver) = EvidenceExporter::bounded(4).expect("evidence queue");
    for sequence in 0..2 {
        let item = EvidenceItem::new(
            format!("fair-evidence-{sequence}"),
            EvidenceKind::ChainProgress,
            EvidenceSource::NodeMetrics,
            0,
            BTreeMap::new(),
        )
        .expect("fair evidence item");
        let record = EvidenceRecord::new(
            item,
            EvidenceAuthority::Observation,
            unix_time_ms(),
            None,
            "fair-test-v1",
        )
        .expect("fair evidence record");
        assert_eq!(exporter.try_export(record), ExportResult::Enqueued);
    }
    let (execution_sender, mut execution_receiver) = mpsc::channel(4);
    for sequence in 0..2 {
        execution_sender
            .try_send(ExecutionObservation {
                transaction_hash: UInt256::from([0x60 + sequence; 32]).to_string(),
                block_height: 0,
                block_hash: UInt256::zero().to_string(),
                execution_stage: TransactionExecutionStage::Application.as_str().to_owned(),
                vm_state: "FAULT".to_owned(),
                exception_category: TransactionExecutionExceptionCategory::VmFault
                    .as_str()
                    .to_owned(),
                gas_consumed: 0,
                schema_version: TRANSACTION_EXECUTION_OBSERVATION_SCHEMA_VERSION,
                rule_version: TRANSACTION_EXECUTION_OBSERVATION_RULE_VERSION,
                observed_at_unix_ms: unix_time_ms(),
            })
            .expect("canonical execution queue");
    }
    let restart = Notify::new();
    // Kept alive so the idle admission-burst arm never reports a closed channel.
    let (_admission_sender, mut admission_receiver) = mpsc::channel(1);
    let mut prefer_evidence = true;
    let mut observed = Vec::new();
    for _ in 0..4 {
        let WorkerEvent::Input(input) = receive_worker_event(
            &mut evidence_receiver,
            &mut execution_receiver,
            &mut None,
            &mut admission_receiver,
            &restart,
            prefer_evidence,
        )
        .await
        else {
            panic!("worker input expected");
        };
        prefer_evidence = matches!(&input, WorkerInput::Execution(_));
        observed.push(matches!(input, WorkerInput::Evidence(_)));
    }
    assert_eq!(observed, vec![true, false, true, false]);
}

#[tokio::test]
async fn consensus_snapshot_uses_persisted_height_and_observed_peer_frontier() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let runtime = AiAgentRuntime::with_audit(
        &section("real-snapshot"),
        system.clone(),
        Arc::new(MemoryAuditLog::default()),
    )
    .expect("runtime");
    let peer_address = "127.0.0.1:30333".parse().expect("peer address");
    system
        .add_peer(peer_address, Some(30333), 0, 0, 7)
        .expect("peer observation");
    wait_until(|| {
        runtime
            .inner
            .peer_observation_available
            .load(Ordering::Acquire)
            && runtime.inner.observed_peer_count.load(Ordering::Acquire) == 1
    })
    .await;

    assert_eq!(
        runtime.try_export_consensus_snapshot(BTreeMap::from([
            ("view".to_string(), json!(2)),
            ("active_validators".to_string(), json!(1)),
            ("expected_validators".to_string(), json!(1)),
        ])),
        EvidenceSubmitResult::Enqueued
    );
    wait_until(|| {
        runtime
            .inner
            .registry
            .lock()
            .records
            .values()
            .any(|record| record.kind == EvidenceKind::ConsensusState)
    })
    .await;
    let record = runtime
        .inner
        .registry
        .lock()
        .records
        .values()
        .find(|record| record.kind == EvidenceKind::ConsensusState)
        .cloned()
        .expect("consensus snapshot record");
    let fields = record.item.fields();
    assert_eq!(record.observed_height, system.current_block_index());
    assert_eq!(fields["local_height"], system.current_block_index());
    assert_eq!(fields["connected_peers"], 1);
    assert_eq!(fields["max_peer_height"], 7);
    assert_eq!(fields["network_height"], 7);
    assert!(
        fields["last_progress_unix_ms"]
            .as_u64()
            .is_some_and(|time| time > 0)
    );
    assert!(
        fields["peer_observed_at_unix_ms"]
            .as_u64()
            .is_some_and(|time| time > 0)
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn disabled_runtime_is_protocol_inert() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let runtime =
        AiAgentRuntime::new(&DiagnosticsSection::default(), system.clone()).expect("runtime");
    assert!(!runtime.is_enabled());
    assert_eq!(
        runtime.try_export(
            EvidenceKind::ConsensusState,
            EvidenceSource::NodeRuntime,
            0,
            BTreeMap::new(),
        ),
        EvidenceSubmitResult::Disabled
    );
    assert_eq!(
        runtime.try_export_execution_observation(&execution_observation(
            &system,
            UInt256::from([0x11; 32]),
        )),
        EvidenceSubmitResult::Disabled
    );
    assert_eq!(runtime.inner.received_events.load(Ordering::Relaxed), 0);
    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "current_thread")]
async fn canonical_execution_queue_full_drops_immediately() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let mut config = section("canonical-queue-full");
    config.evidence_queue_capacity = 1;
    let runtime =
        AiAgentRuntime::with_audit(&config, system.clone(), Arc::new(MemoryAuditLog::default()))
            .expect("runtime");
    let observation = execution_observation(&system, UInt256::from([0x12; 32]));
    assert_eq!(
        runtime.try_export_execution_observation(&observation),
        EvidenceSubmitResult::Enqueued
    );
    let started = std::time::Instant::now();
    assert_eq!(
        runtime.try_export_execution_observation(&observation),
        EvidenceSubmitResult::DroppedFull
    );
    assert!(started.elapsed() < Duration::from_millis(50));
    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_observer_ignores_worker_lock_during_concurrent_restart() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let runtime = AiAgentRuntime::with_audit(
        &section("observer-worker-lock"),
        system.clone(),
        Arc::new(MemoryAuditLog::default()),
    )
    .expect("runtime");
    let generation = runtime.inner.worker_generation.load(Ordering::Acquire);
    let worker_guard = runtime.inner.worker.lock();
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let observer_runtime = runtime.clone();
    let observer_system = system.clone();
    let observer = std::thread::spawn(move || {
        for _ in 0..64 {
            observer_runtime.request_worker_restart();
        }
        let started = std::time::Instant::now();
        let result = persist_faulting_block(&observer_system);
        result_tx
            .send((started.elapsed(), result))
            .expect("observer result");
    });
    let (elapsed, result) = result_rx
        .recv_timeout(Duration::from_millis(500))
        .expect("canonical observer blocked on worker management lock");
    assert!(elapsed < Duration::from_millis(500));
    assert_eq!(result.0, VmState::FAULT);
    observer.join().expect("observer thread");
    assert!(runtime.inner.worker_generation.load(Ordering::Acquire) > generation);
    drop(worker_guard);
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn canonical_persistence_fault_enters_runtime_as_observation_only() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let config = section("canonical-fault");
    let runtime =
        AiAgentRuntime::with_audit(&config, system.clone(), Arc::new(MemoryAuditLog::default()))
            .expect("runtime");
    runtime.configure_mempool(&config).expect("mempool config");

    let (vm_state, _, gas_consumed, block_hash, transaction_hash) = persist_faulting_block(&system);
    assert_eq!(vm_state, VmState::FAULT);
    let record = wait_for_execution_observation(&runtime, &transaction_hash.to_string()).await;
    let fields = record.item.fields();
    assert_eq!(record.authority, EvidenceAuthority::Observation);
    assert_eq!(record.kind, EvidenceKind::TransactionExecution);
    assert_eq!(record.source, EvidenceSource::NodeRuntime);
    assert_eq!(record.observed_height, 1);
    assert_eq!(record.tip_height, 1);
    assert_eq!(
        record.tip_hash.as_deref(),
        Some(block_hash.to_string().as_str())
    );
    assert_eq!(record.rule_version, config.rule_version);
    assert_eq!(fields["transaction_hash"], transaction_hash.to_string());
    assert_eq!(fields["block_height"], 1);
    assert_eq!(fields["block_hash"], block_hash.to_string());
    assert_eq!(fields["execution_stage"], "application");
    assert_eq!(fields["vm_state"], "FAULT");
    assert_eq!(fields["exception_category"], "caught_vm_exception");
    assert_eq!(fields["gas_consumed"], gas_consumed);
    assert_eq!(fields["schema_version"], 1);
    assert_eq!(
        fields["observation_rule_version"],
        "canonical-transaction-execution-v1"
    );
    assert_eq!(fields["rule_version"], config.rule_version);
    assert!(
        fields["observed_at_unix_ms"]
            .as_u64()
            .is_some_and(|value| value > 0)
    );
    assert_eq!(fields["default_disposition"], "observe_only");
    assert_eq!(fields["attack_classification"], "not_determined");
    assert!(!fields.contains_key("script"));
    assert!(
        runtime
            .transaction_finding(&transaction_hash.to_string())
            .is_none()
    );
    assert_eq!(system.mempool().lock().quarantine_count(unix_time_ms()), 0);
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
async fn node_openai_provider_performs_bounded_real_http_request() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind provider server");
    let endpoint = url::Url::parse(&format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().expect("provider server address")
    ))
    .expect("provider endpoint");
    let (request_sender, request_receiver) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept provider request");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set provider read timeout");
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let count = stream.read(&mut buffer).expect("read provider request");
            assert_ne!(count, 0, "provider request ended before its headers");
            request.extend_from_slice(&buffer[..count]);
        }
        request_sender
            .send(String::from_utf8_lossy(&request).into_owned())
            .expect("capture provider request");
        let body = json!({
            "choices": [{"message": {"content": "{\"diagnosis\":\"local\"}"}}],
            "usage": {"prompt_tokens": 17, "completion_tokens": 5}
        })
        .to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("write provider response");
    });

    let credential_name = format!("NEO_NODE_TEST_PROVIDER_{}", std::process::id());
    // SAFETY: this process-unique variable is not read or written by any other test.
    unsafe { std::env::set_var(&credential_name, "local-test-credential") };
    let provider = build_model_provider(Some(&crate::config::ModelProviderSection {
        kind: ProviderKind::OpenAiCompatible,
        endpoint,
        model: "local-diagnostic-model".to_owned(),
        credential_env: Some(
            neo_node::probe::ai_agent::CredentialEnv::new(&credential_name)
                .expect("credential name"),
        ),
        limits: neo_node::probe::ai_agent::RuntimeLimits {
            max_retries: 0,
            ..neo_node::probe::ai_agent::RuntimeLimits::default()
        },
    }))
    .expect("build node provider");
    let response = provider
        .complete(ModelRequest {
            system_instruction: "diagnose only".to_owned(),
            evidence_json: "{\"kind\":\"test\"}".to_owned(),
            max_output_tokens: 32,
        })
        .await
        .expect("complete local provider request");
    // SAFETY: see the corresponding set_var above.
    unsafe { std::env::remove_var(&credential_name) };

    assert_eq!(response.content, "{\"diagnosis\":\"local\"}");
    assert_eq!(response.input_tokens, Some(17));
    assert_eq!(response.output_tokens, Some(5));
    let request = request_receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("captured provider request");
    assert!(request.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer local-test-credential\r\n")
    );
    server.join().expect("provider server task");
}

#[tokio::test]
async fn explicitly_enabled_restricted_probe_fails_runtime_startup_closed() {
    let directory = tempfile::tempdir().expect("probe worker directory");
    let executable = directory.path().join(if cfg!(windows) {
        "neo-probe.exe"
    } else {
        "neo-probe"
    });
    std::fs::write(&executable, b"not a sandbox boundary").expect("probe worker fixture");
    let mut section = section("unsupported-native-probe");
    section.restricted_probe_enabled = true;
    section.restricted_probe_worker_path = executable.to_string_lossy().into_owned();
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");

    let Err(error) = AiAgentRuntime::new(&section, system.clone()) else {
        panic!("native probe must fail closed")
    };
    assert!(
        error.to_string().contains("unsupported"),
        "unexpected startup error: {error:#}"
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn disabled_full_or_closed_sink_cannot_change_fault_result_or_state_root() {
    let disabled_system = NeoSystem::new_with_state_service(
        ProtocolSettings::default(),
        None,
        None,
        Some(state_service_settings()),
    )
    .expect("disabled system");
    let disabled_runtime =
        AiAgentRuntime::new(&DiagnosticsSection::default(), disabled_system.clone())
            .expect("disabled runtime");
    assert!(!disabled_runtime.is_enabled());
    let disabled_result = persist_faulting_block(&disabled_system);
    let disabled_root_hash = persisted_root_hash(&disabled_system, 1);

    let full_system = NeoSystem::new_with_state_service(
        ProtocolSettings::default(),
        None,
        None,
        Some(state_service_settings()),
    )
    .expect("full system");
    let (full_sink, mut full_receiver) = mpsc::channel(1);
    full_sink
        .try_send(system_execution_observation(
            &full_system,
            UInt256::from([0x22; 32]),
        ))
        .expect("seed full canonical queue");
    full_system
        .register_transaction_execution_sink(full_sink)
        .expect("register full sink");
    let full_result = persist_faulting_block(&full_system);
    let full_root_hash = persisted_root_hash(&full_system, 1);
    assert_eq!(
        full_receiver
            .recv()
            .await
            .expect("queue seed")
            .transaction_hash,
        UInt256::from([0x22; 32])
    );

    let closed_system = NeoSystem::new_with_state_service(
        ProtocolSettings::default(),
        None,
        None,
        Some(state_service_settings()),
    )
    .expect("closed sink system");
    let (closed_sink, closed_receiver) = mpsc::channel(1);
    drop(closed_receiver);
    closed_system
        .register_transaction_execution_sink(closed_sink)
        .expect("register closed sink");
    let closed_result = persist_faulting_block(&closed_system);
    let closed_root_hash = persisted_root_hash(&closed_system, 1);

    assert_eq!(disabled_result, full_result);
    assert_eq!(disabled_result, closed_result);
    assert_eq!(disabled_result.0, VmState::FAULT);
    assert_ne!(disabled_root_hash, UInt256::zero());
    assert_eq!(disabled_root_hash, full_root_hash);
    assert_eq!(disabled_root_hash, closed_root_hash);
    assert_eq!(disabled_system.current_block_index(), 1);
    assert_eq!(full_system.current_block_index(), 1);
    assert_eq!(closed_system.current_block_index(), 1);
    assert_eq!(disabled_system.block_hash_at(1), Some(disabled_result.3));
    assert_eq!(full_system.block_hash_at(1), Some(full_result.3));
    assert_eq!(closed_system.block_hash_at(1), Some(closed_result.3));
    disabled_system.shutdown().await.expect("disabled shutdown");
    full_system.shutdown().await.expect("full shutdown");
    closed_system
        .shutdown()
        .await
        .expect("closed sink shutdown");
}

#[tokio::test]
async fn repeated_local_execution_fault_creates_probe_candidate_without_action() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let config = section("reproducible-execution-fault");
    let runtime =
        AiAgentRuntime::with_audit(&config, system.clone(), Arc::new(MemoryAuditLog::default()))
            .expect("runtime");
    let transaction_hash = UInt256::from([0x24; 32]);
    let observation = execution_observation(&system, transaction_hash);

    assert_eq!(
        runtime.try_export_execution_observation(&observation),
        EvidenceSubmitResult::Enqueued
    );
    wait_until(|| runtime.inner.received_events.load(Ordering::Relaxed) >= 1).await;
    assert!(
        runtime
            .transaction_finding(&transaction_hash.to_string())
            .is_none()
    );

    assert_eq!(
        runtime.try_export_execution_observation(&observation),
        EvidenceSubmitResult::Enqueued
    );
    let candidate = wait_for_transaction_finding(&runtime, &transaction_hash.to_string()).await;
    assert_eq!(candidate.authority, EvidenceAuthority::DeterministicRule);
    assert_eq!(
        candidate.item.fields()["candidate_action"],
        "restricted_probe_candidate"
    );
    assert_eq!(candidate.item.fields()["reproducible_count"], 2);
    assert_eq!(system.mempool().lock().quarantine_count(unix_time_ms()), 0);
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
async fn trusted_local_observation_can_trigger_controlled_stall_action() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let config = section("trusted-stall");
    let runtime =
        AiAgentRuntime::with_audit(&config, system.clone(), Arc::new(MemoryAuditLog::default()))
            .expect("runtime");
    let local_height = u64::from(system.current_block_index());
    runtime.inner.last_progress_unix_ms.store(
        unix_time_ms().saturating_sub(StallPolicy::default().level1_after_ms + 1),
        Ordering::Release,
    );
    runtime
        .inner
        .observed_peer_height
        .store(local_height, Ordering::Release);
    runtime
        .inner
        .observed_peer_count
        .store(1, Ordering::Release);
    runtime
        .inner
        .peer_observed_at_unix_ms
        .store(unix_time_ms(), Ordering::Release);
    runtime
        .inner
        .peer_observation_available
        .store(true, Ordering::Release);
    assert_eq!(
        runtime.inner.sampling_interval_ms.load(Ordering::Acquire),
        200
    );
    assert_eq!(
        runtime.try_export_consensus_snapshot(BTreeMap::from([
            ("view".to_string(), json!(1)),
            ("active_validators".to_string(), json!(1)),
            ("expected_validators".to_string(), json!(1)),
        ])),
        EvidenceSubmitResult::Enqueued
    );
    wait_until(|| runtime.inner.analyzed_events.load(Ordering::Relaxed) == 1).await;
    wait_until(|| runtime.inner.sampling_interval_ms.load(Ordering::Acquire) == 100).await;
    assert!(runtime.inner.received_events.load(Ordering::Relaxed) >= 1);
    let audit = runtime.audit_snapshot().await;
    assert!(audit.iter().any(|event| {
        event.kind == AuditEventKind::OperationalActionExecuted
            && event.action.as_deref() == Some("IncreaseSampling")
    }));
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stall_action_and_worker_inputs_do_not_wait_for_the_model_provider() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let mut config = section("slow-model-stall");
    // The endpoint accepts the connection but never answers, so every model
    // call runs into its timeout.
    let unreachable = TcpListener::bind("127.0.0.1:0").expect("bind silent endpoint");
    config.model_provider = Some(ModelProviderSection {
        kind: ProviderKind::Ollama,
        endpoint: format!(
            "http://{}/v1/completions",
            unreachable.local_addr().expect("address")
        )
        .parse()
        .expect("provider endpoint"),
        model: "silent-model".to_owned(),
        credential_env: None,
        limits: RuntimeLimits {
            request_timeout_ms: 10_000,
            ..RuntimeLimits::default()
        },
    });
    let runtime =
        AiAgentRuntime::with_audit(&config, system.clone(), Arc::new(MemoryAuditLog::default()))
            .expect("runtime");
    stalled_since_level1(&runtime, &system);

    assert_eq!(
        runtime.try_export_consensus_snapshot(consensus_snapshot()),
        EvidenceSubmitResult::Enqueued
    );
    // The deterministic sampling action is applied while the model call is
    // still pending.
    wait_until(|| runtime.inner.sampling_interval_ms.load(Ordering::Acquire) == 100).await;

    // The worker keeps consuming inputs behind the pending model call.
    stalled_since_level1(&runtime, &system);
    assert_eq!(
        runtime.try_export_consensus_snapshot(consensus_snapshot()),
        EvidenceSubmitResult::Enqueued
    );
    wait_until(|| runtime.inner.analyzed_events.load(Ordering::Relaxed) == 2).await;
    assert!(
        runtime
            .audit_snapshot()
            .await
            .iter()
            .filter(|event| event.kind == AuditEventKind::ModelRequested)
            .count()
            <= 1
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn sampling_interval_returns_to_its_base_once_the_detector_sees_progress() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let runtime = AiAgentRuntime::with_audit(
        &section("sampling-restore"),
        system.clone(),
        Arc::new(MemoryAuditLog::default()),
    )
    .expect("runtime");
    stalled_since_level1(&runtime, &system);
    assert_eq!(
        runtime.try_export_consensus_snapshot(consensus_snapshot()),
        EvidenceSubmitResult::Enqueued
    );
    wait_until(|| runtime.inner.sampling_interval_ms.load(Ordering::Acquire) == 100).await;

    runtime
        .inner
        .last_progress_unix_ms
        .store(unix_time_ms(), Ordering::Release);
    assert_eq!(
        runtime.try_export_consensus_snapshot(consensus_snapshot()),
        EvidenceSubmitResult::Enqueued
    );
    wait_until(|| runtime.inner.sampling_interval_ms.load(Ordering::Acquire) == 200).await;
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn malicious_model_consensus_state_is_audited_and_cannot_trigger_action() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
    let config = section("model-stall-reject");
    let runtime =
        AiAgentRuntime::with_audit(&config, system.clone(), Arc::new(MemoryAuditLog::default()))
            .expect("runtime");
    runtime.inner.last_progress_unix_ms.store(
        unix_time_ms().saturating_sub(StallPolicy::default().level3_after_ms + 1),
        Ordering::Release,
    );
    let item = EvidenceItem::new(
        "malicious-model-stall",
        EvidenceKind::ConsensusState,
        EvidenceSource::ConsensusSnapshot,
        0,
        BTreeMap::from([
            ("network_height".to_string(), json!(1)),
            ("view".to_string(), json!(9)),
            ("connected_peers".to_string(), json!(8)),
            ("active_validators".to_string(), json!(7)),
            ("expected_validators".to_string(), json!(7)),
        ]),
    )
    .expect("model consensus item");
    let record = EvidenceRecord::new_with_context(
        item,
        EvidenceAuthority::Model,
        unix_time_ms(),
        None,
        0,
        system.block_hash_at(0).map(|tip| tip.to_string()),
        config.rule_version.clone(),
    )
    .expect("model consensus record");
    assert_eq!(
        runtime.try_submit_record(record),
        EvidenceSubmitResult::Enqueued
    );

    wait_until(|| runtime.inner.received_events.load(Ordering::Relaxed) == 1).await;
    let mut rejected_audit = None;
    for _ in 0..100 {
        let events = runtime.audit_snapshot().await;
        if events.iter().any(|event| {
            event.kind == AuditEventKind::DiagnosisRejected
                && event.outcome_code == "model_authority_rejected"
        }) {
            rejected_audit = Some(events);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let audit = rejected_audit.expect("model detector input rejection audit");
    assert!(
        runtime
            .inner
            .registry
            .lock()
            .records
            .contains_key("malicious-model-stall")
    );
    assert_eq!(runtime.inner.analyzed_events.load(Ordering::Relaxed), 0);
    assert_eq!(
        runtime.inner.sampling_interval_ms.load(Ordering::Acquire),
        200
    );
    assert_eq!(system.mempool().lock().quarantine_count(unix_time_ms()), 0);
    assert!(
        !audit
            .iter()
            .any(|event| { event.kind == AuditEventKind::OperationalActionExecuted })
    );
    system.shutdown().await.expect("shutdown");
}
