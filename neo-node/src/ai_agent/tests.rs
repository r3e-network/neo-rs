#![allow(dead_code, unused_imports)]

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

mod part_1;
mod part_2;

pub(super) fn persisted_root_hash(system: &NeoSystem, index: u32) -> UInt256 {
    let key = StorageKey::create_with_uint32(i32::MIN, 0xf0, index);
    let item = system.store().try_get(&key).expect("persisted state root");
    UInt256::from_bytes(&item.value()[..32]).expect("state root hash")
}

#[derive(Debug)]
pub(super) struct FailingAudit;

#[async_trait]
impl AuditLog for FailingAudit {
    async fn append(&self, _input: AuditInput) -> Result<AuditEvent, AuditError> {
        Err(AuditError::Unavailable)
    }

    async fn snapshot(&self) -> Result<Vec<AuditEvent>, AuditError> {
        Err(AuditError::Unavailable)
    }
}

#[derive(Debug)]
pub(super) struct FailOnCallAudit {
    pub(super) fail_on: usize,
    pub(super) calls: AtomicUsize,
    pub(super) inner: MemoryAuditLog,
}

impl FailOnCallAudit {
    pub(super) fn new(fail_on: usize) -> Self {
        Self {
            fail_on,
            calls: AtomicUsize::new(0),
            inner: MemoryAuditLog::default(),
        }
    }
}

#[async_trait]
impl AuditLog for FailOnCallAudit {
    async fn append(&self, input: AuditInput) -> Result<AuditEvent, AuditError> {
        let call = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
        if call == self.fail_on {
            Err(AuditError::Unavailable)
        } else {
            self.inner.append(input).await
        }
    }

    async fn snapshot(&self) -> Result<Vec<AuditEvent>, AuditError> {
        self.inner.snapshot().await
    }
}

pub(super) fn section(name: &str) -> DiagnosticsSection {
    let audit_path =
        std::env::temp_dir().join(format!("neo-task9-{name}-{}.jsonl", std::process::id()));
    // The durable audit journal and the action store resume existing files
    // (the audit window is seeded from the resumed tail), and Windows reuses
    // process IDs, so a leftover journal from a previous test run with this
    // PID would leak its events into this run's `audit_snapshot()`. Remove
    // every stale generation (active file, rotated `.1`/`.2`, action store)
    // before handing the path to the runtime.
    for suffix in ["", ".1", ".2", ".actions", ".actions.1", ".actions.2"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", audit_path.display()));
    }
    DiagnosticsSection {
        enabled: true,
        observe_only: false,
        audit_enabled: true,
        audit_path: audit_path.to_string_lossy().into_owned(),
        evidence_queue_capacity: 16,
        event_freshness_ms: 10_000,
        sampling_interval_ms: 200,
        ..DiagnosticsSection::default()
    }
}

pub(super) fn state_service_settings() -> StateServiceSettings {
    StateServiceSettings {
        full_state: false,
        path: "Data_MPT_DiagnosticsTest".to_owned(),
        network: ProtocolSettings::default().network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: neo_system::state_service::UnhandledExceptionPolicy::StopPlugin,
    }
}

pub(super) async fn wait_for_transaction_finding(
    runtime: &AiAgentRuntime,
    hash: &str,
) -> EvidenceRecord {
    for _ in 0..100 {
        if let Some(record) = runtime.transaction_finding(hash) {
            return record;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("deterministic transaction finding was not received");
}

/// Returns the deterministic transaction-validation finding for `hash`
/// carrying the given `action` field (`record_only`,
/// `quarantine_transaction` or `release_transaction`).
pub(super) fn transaction_validation_finding_with_action(
    runtime: &AiAgentRuntime,
    hash: &str,
    action: &str,
) -> Option<EvidenceRecord> {
    runtime
        .inner
        .registry
        .lock()
        .records
        .values()
        .find(|record| {
            record.authority == EvidenceAuthority::DeterministicRule
                && record.transaction_hash.as_deref() == Some(hash)
                && record.item.fields().get("action").and_then(Value::as_str) == Some(action)
        })
        .cloned()
}

pub(super) async fn wait_for_execution_observation(
    runtime: &AiAgentRuntime,
    hash: &str,
) -> EvidenceRecord {
    for _ in 0..100 {
        if let Some(record) = runtime.execution_observation(hash) {
            return record;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("canonical transaction execution observation was not received");
}

pub(super) fn faulting_block(system: &NeoSystem) -> (Block, UInt256) {
    let mut transaction = Transaction::new();
    transaction.set_nonce(13);
    transaction.set_valid_until_block(100);
    transaction.set_script(vec![OpCode::ABORT.byte()]);
    transaction.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::GLOBAL)]);
    transaction.set_witnesses(vec![Witness::new()]);
    let transaction_hash = transaction.try_hash().expect("transaction hash");

    let mut genesis = system.genesis_block().as_ref().clone();
    let mut header = Header::new();
    header.set_index(1);
    header.set_prev_hash(genesis.hash());
    header.set_next_consensus(UInt160::zero());
    header.set_timestamp(1);
    header.witness = Witness::new();

    let mut block = Block::new();
    block.header = header;
    block.transactions = vec![transaction];
    block.try_rebuild_merkle_root().expect("merkle root");
    (block, transaction_hash)
}

pub(super) fn persist_faulting_block(
    system: &NeoSystem,
) -> (VmState, Option<String>, i64, UInt256, UInt256) {
    let (mut block, transaction_hash) = faulting_block(system);
    let block_hash = block.try_hash().expect("block hash");
    let executed = system
        .persist_block_with_receipts(block.clone())
        .expect("persist faulting block");
    let transaction_result = executed
        .into_iter()
        .find(|result| result.transaction.is_some())
        .expect("transaction execution result");
    (
        transaction_result.vm_state,
        transaction_result.exception,
        transaction_result.gas_consumed,
        block_hash,
        transaction_hash,
    )
}

pub(super) fn system_execution_observation(
    system: &NeoSystem,
    transaction_hash: UInt256,
) -> SystemTransactionExecutionObservation {
    SystemTransactionExecutionObservation {
        transaction_hash,
        block_height: system.current_block_index(),
        block_hash: system
            .block_hash_at(system.current_block_index())
            .expect("current block hash"),
        execution_stage: TransactionExecutionStage::Application,
        vm_state: VmState::FAULT,
        exception_category: TransactionExecutionExceptionCategory::CaughtVmException,
        gas_consumed: 7,
        schema_version: TRANSACTION_EXECUTION_OBSERVATION_SCHEMA_VERSION,
        rule_version: TRANSACTION_EXECUTION_OBSERVATION_RULE_VERSION,
        observed_at_unix_ms: unix_time_ms(),
    }
}

pub(super) fn execution_observation(
    system: &NeoSystem,
    transaction_hash: UInt256,
) -> ExecutionObservation {
    let observation = system_execution_observation(system, transaction_hash);
    ExecutionObservation {
        transaction_hash: observation.transaction_hash.to_string(),
        block_height: observation.block_height,
        block_hash: observation.block_hash.to_string(),
        execution_stage: observation.execution_stage.as_str().to_owned(),
        vm_state: format!("{:?}", observation.vm_state).to_ascii_uppercase(),
        exception_category: observation.exception_category.as_str().to_owned(),
        gas_consumed: observation.gas_consumed,
        schema_version: observation.schema_version,
        rule_version: observation.rule_version,
        observed_at_unix_ms: observation.observed_at_unix_ms,
    }
}

pub(super) fn request(
    action: OperationalAction,
    target: Option<String>,
    record: &EvidenceRecord,
) -> OperationalActionRequest {
    OperationalActionRequest {
        action,
        target,
        evidence: vec![ActionEvidence {
            id: record.id.clone(),
            content_hash: record.content_hash.clone(),
            authority: record.authority,
        }],
        model_recommended: false,
    }
}

pub(super) fn deterministic_record(
    runtime: &AiAgentRuntime,
    id: &str,
    transaction_hash: Option<String>,
    observed_at_unix_ms: u64,
) -> EvidenceRecord {
    let mut fields = BTreeMap::from([
        (
            "rule_version".to_string(),
            json!(runtime.inner.config.rule_version),
        ),
        ("action".to_string(), json!("test_action")),
    ]);
    if let Some(hash) = transaction_hash.as_ref() {
        fields.insert("transaction_hash".to_string(), json!(hash));
    }
    let item = EvidenceItem::new(
        id,
        EvidenceKind::DetectorFinding,
        EvidenceSource::DeterministicDetector,
        0,
        fields,
    )
    .expect("item");
    EvidenceRecord::new_with_context(
        item,
        EvidenceAuthority::DeterministicRule,
        observed_at_unix_ms,
        transaction_hash,
        0,
        runtime
            .inner
            .host
            .chain
            .block_hash_at(0)
            .map(|hash| hash.display),
        runtime.inner.config.rule_version.clone(),
    )
    .expect("record")
}

pub(super) fn runtime_with_action_store(
    config: &DiagnosticsSection,
    system: Arc<NeoSystem>,
    audit: Arc<dyn AuditLog>,
) -> (TempDir, AiAgentRuntime, Arc<DurableActionStore>) {
    let directory = tempfile::tempdir().expect("action store directory");
    let store = Arc::new(
        DurableActionStore::open(directory.path().join("actions.jsonl")).expect("action store"),
    );
    let runtime = AiAgentRuntime::initialize(config, system, audit, Some(store.clone()))
        .expect("runtime with action store");
    (directory, runtime, store)
}

pub(super) fn set_gas_balance(snapshot: &PersistenceDataCache, account: UInt160, amount: i64) {
    let key = StorageKey::create_with_uint160(GasToken::new().id(), PREFIX_ACCOUNT, &account);
    let state = AccountState::with_balance(BigInt::from(amount));
    let bytes = BinarySerializer::serialize_stack_value(
        &state.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize account state");
    snapshot.update(key, StorageItem::from_bytes(bytes));
}

pub(super) fn signed_probe_transaction(
    settings: &ProtocolSettings,
    key_seed: u8,
    nonce: u32,
) -> Transaction {
    let keypair = KeyPair::from_private_key(&[key_seed; 32]).expect("probe keypair");
    let mut transaction = Transaction::new();
    transaction.set_nonce(nonce);
    transaction.set_valid_until_block(100);
    transaction.set_system_fee(0);
    transaction.set_network_fee(1_0000_0000);
    transaction.set_script(vec![OpCode::PUSH1.byte()]);
    transaction.set_signers(vec![Signer::new(
        keypair.get_script_hash(),
        WitnessScope::GLOBAL,
    )]);
    let sign_data = get_sign_data_vec(&transaction, settings.network).expect("sign data");
    let signature = keypair.sign(&sign_data).expect("probe signature");
    let mut invocation = Vec::with_capacity(signature.len() + 2);
    invocation.push(OpCode::PUSHDATA1.byte());
    invocation.push(signature.len() as u8);
    invocation.extend_from_slice(&signature);
    transaction.set_witnesses(vec![Witness::new_with_scripts(
        invocation,
        keypair.get_verification_script(),
    )]);
    transaction
}

/// Seeds the system mempool with a fully verified transaction (plus one
/// filler from a second sender, because the mempool's quarantine impact
/// limit always keeps at least one unquarantined transaction in the
/// pool) and returns the transaction hash together with its unsigned
/// serialization, the exact bytes the probe contract hashes.
pub(super) fn seed_verified_transactions(system: &NeoSystem, key_seed: u8) -> (UInt256, Vec<u8>) {
    let settings = ProtocolSettings::default();
    let snapshot = PersistenceDataCache::new(false);
    let transaction = signed_probe_transaction(&settings, key_seed, u32::from(key_seed));
    let filler = signed_probe_transaction(
        &settings,
        key_seed.wrapping_add(0x40),
        u32::from(key_seed) + 0x40,
    );
    set_gas_balance(
        &snapshot,
        transaction.sender().expect("transaction sender"),
        5_0000_0000,
    );
    set_gas_balance(
        &snapshot,
        filler.sender().expect("filler sender"),
        5_0000_0000,
    );
    {
        let mempool = system.mempool();
        let mut pool = mempool.lock();
        assert_eq!(
            pool.try_add(filler, &snapshot, &settings),
            VerifyResult::Succeed
        );
        assert_eq!(
            pool.try_add(transaction.clone(), &snapshot, &settings),
            VerifyResult::Succeed
        );
    }
    let mut writer = BinaryWriter::new();
    transaction
        .serialize_unsigned(&mut writer)
        .expect("serialize unsigned probe transaction");
    let transaction_bytes = writer.into_bytes();
    let hash = transaction.try_hash().expect("probe transaction hash");
    (hash, transaction_bytes)
}

pub(super) fn successful_probe_controller_result(
    system: &NeoSystem,
    store: Option<&DurableActionStore>,
    seed: u8,
    authorizer_rule_version: &str,
) -> ProbeCompletion {
    // The probe transaction must be a genuinely verified mempool
    // transaction: the trusted quarantine effect only labels transactions
    // the mempool actually holds, and the contract's natural-order sha256
    // hex of the unsigned serialization resolves back to the very same
    // on-chain hash.
    let (transaction_hash, transaction_bytes) = seed_verified_transactions(system, seed);
    let transaction_hash = Hex::encode(transaction_hash.to_array());
    let now = unix_time_ms().max(2);
    let operation_id = OperationId::new(format!("task36-operation-{seed}")).unwrap();
    let run_id = RunId::new(format!("task36-run-{seed}")).unwrap();
    let height = system.current_block_index();
    let job = ProbeJob::new(
        operation_id.clone(),
        run_id.clone(),
        ProbeAction::TransactionPreflight,
        ProbeTransaction {
            transaction_hash,
            transaction_bytes,
        },
        ProbeContext {
            observed_height: height,
            tip_hash: canonical_block_hash(&system.block_hash_at(height).expect("snapshot root")),
            requested_at_unix_ms: now,
            node_instance_id: "task36-local-diagnostics".to_owned(),
        },
        ProbeBuild {
            binary_hash: "bc".repeat(32),
            version: "neo-probe-task36".to_owned(),
        },
        ProbeBudget {
            max_duration_ms: 1_000,
            max_output_bytes: 4_096,
            max_observations: 8,
        },
        AuthorizerMetadata {
            evidence_id: format!("task36-authorizer-{seed}"),
            evidence_hash: "cd".repeat(32),
            authority: EvidenceAuthority::DeterministicRule,
            rule_version: authorizer_rule_version.to_owned(),
            authorized_at_unix_ms: now - 1,
        },
    )
    .expect("probe job");
    let binding_hash = job.binding_hash().expect("job binding");
    // Mirror the controller's durable StartProbeRequest lifecycle so the
    // runtime completion consumer's durable-state verification observes
    // exactly what a real controller persists for a completed probe.
    if let Some(store) = store {
        let binding = ActionBinding::new(
            operation_id.clone(),
            OperationalAction::StartProbeRequest,
            Some(format!("{run_id}:{binding_hash}")),
            vec![format!("task36-authorizer-{seed}")],
            vec!["cd".repeat(32)],
            authorizer_rule_version.to_owned(),
        )
        .expect("probe operation binding");
        assert!(matches!(
            store.admit(binding, now),
            Ok(AdmitOutcome::Admitted(_))
        ));
        store
            .mark_running(&operation_id, now)
            .expect("probe operation running");
        store
            .mark_completed(&operation_id, now)
            .expect("probe operation completed");
    }
    let replay = ProbeOutcome {
        schema_version: neo_node::probe::ai_agent::PROBE_SCHEMA_VERSION,
        operation_id: operation_id.clone(),
        run_id: run_id.clone(),
        action: ProbeAction::TransactionPreflight,
        job_hash: binding_hash,
        reported_authority: EvidenceAuthority::Observation,
        status: ProbeOutcomeStatus::Succeeded,
        started_at_unix_ms: now,
        completed_at_unix_ms: now,
        observations: BTreeMap::from([(
            "preflight".to_owned(),
            json!({
                "accepted": false,
                "repeatable": true,
                "classification": "deterministic_attack_transaction"
            }),
        )]),
    };
    let identity = TrustedLocalDiagnosticsIdentity::from_job(&job).expect("trusted identity");
    let result = ProbeResultValidator
        .validate_double_replay(&identity, &job, replay.clone(), replay, unix_time_ms())
        .expect("validated double replay");
    ProbeCompletion {
        operation_id,
        run_id,
        result: Some(result),
    }
}

pub(super) fn expected_probe_action_id(
    runtime: &AiAgentRuntime,
    controller_result: &ProbeCompletion,
) -> OperationId {
    let result = controller_result
        .result
        .as_ref()
        .expect("completed probe result expected");
    let finding = ProbeDeterministicRule
        .evaluate(result)
        .expect("fixed rule")
        .expect("transaction isolation finding");
    let record = finding.record();
    runtime
        .durable_action_binding(
            &action_request(
                OperationalAction::QuarantineTransaction,
                record.transaction_hash.clone(),
                record,
            ),
            std::slice::from_ref(record),
        )
        .expect("durable probe action binding")
        .operation_id
}

pub(super) async fn wait_until(predicate: impl Fn() -> bool) {
    for _ in 0..100 {
        if predicate() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition was not reached");
}

/// Puts the runtime in the same stalled state as the test above: no local
/// progress for longer than the level-1 threshold, one peer at the local height.
pub(super) fn stalled_since_level1(runtime: &AiAgentRuntime, system: &NeoSystem) {
    runtime.inner.last_progress_unix_ms.store(
        unix_time_ms().saturating_sub(StallPolicy::default().level1_after_ms + 1),
        Ordering::Release,
    );
    runtime
        .inner
        .observed_peer_height
        .store(u64::from(system.current_block_index()), Ordering::Release);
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
}

pub(super) fn consensus_snapshot() -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("view".to_string(), json!(1)),
        ("active_validators".to_string(), json!(1)),
        ("expected_validators".to_string(), json!(1)),
    ])
}
