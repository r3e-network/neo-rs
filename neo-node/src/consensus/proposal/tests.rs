use super::*;
use neo_execution::ledger::DEFAULT_MEMPOOL_WITNESS_TIMEOUT;
use neo_execution::native::{
    AccountState, GasToken, NativeContract, fungible_token::PREFIX_ACCOUNT,
};
use neo_primitives::{TransactionRemovalReason, WitnessScope};
use neo_protocol::{ProtocolSettings, payloads::Signer};
use neo_storage::{StorageItem, StorageKey};
use neo_system::{
    NeoSystem,
    mempool::{BlacklistDimension, script_sha256},
};
use neo_vm::{BinarySerializer, ExecutionEngineLimits, OpCode};
use std::time::Duration;

const TEST_NETWORK: u32 = 99_102_618;

// The single instruction witness succeeds without a deadline. A fixed
// proposal clock can then exercise the real VM timeout without a slow script.
fn fixture() -> (Arc<NeoSystem>, Transaction) {
    fixture_with_witness(vec![OpCode::PUSH1.byte()], TEST_NETWORK)
}

fn fixture_with_witness(script: Vec<u8>, admission_network: u32) -> (Arc<NeoSystem>, Transaction) {
    let settings = ProtocolSettings {
        network: TEST_NETWORK,
        seed_list: Vec::new(),
        ..Default::default()
    };
    let system = NeoSystem::new(settings, None, None).unwrap();
    let witness = Witness::new_with_scripts(vec![], script);
    let sender = witness.script_hash();
    let mut tx = Transaction::new();
    tx.set_signers(vec![Signer::new(sender, WitnessScope::NONE)]);
    tx.set_witnesses(vec![witness]);
    tx.set_script(vec![OpCode::PUSH1.byte()]);
    tx.set_valid_until_block(42);
    tx.set_system_fee(1);
    tx.set_network_fee(100_000_000);
    let key = StorageKey::create_with_uint160(GasToken::new().id(), PREFIX_ACCOUNT, &sender);
    let balance = AccountState::with_balance(500_000_000i64.into());
    let bytes = BinarySerializer::serialize_stack_value(
        &balance.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .unwrap();
    let mut store = system.context().store_snapshot_cache();
    store
        .try_update(key, StorageItem::from_bytes(bytes))
        .unwrap();
    store.try_commit().unwrap();
    let mut admission = system.settings().clone();
    admission.network = admission_network;
    assert_eq!(
        system
            .mempool()
            .lock()
            .try_add(tx.clone(), system.store_cache().data_cache(), &admission),
        VerifyResult::Succeed
    );
    system.tx_firewall().set_auto_strike_enabled(true);
    (system, tx)
}

fn expired_witness(source: &mut MempoolCandidateSource, remaining: Duration) {
    let end = Instant::now();
    let mut clock = [end - PROPOSAL_BUILD_TIME_BUDGET, end - remaining].into_iter();
    assert!(
        source
            .collect_candidate_hashes(1, || clock.next().unwrap())
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn truncated_proposal_deadline_only_skips_the_current_round() {
    let (system, tx) = fixture();
    let mut source = MempoolCandidateSource::new(system.clone());
    expired_witness(
        &mut source,
        DEFAULT_MEMPOOL_WITNESS_TIMEOUT - Duration::from_nanos(1),
    );
    assert!(system.mempool().lock().contains_key(&tx.hash()));
    assert_eq!(source.proposal_candidate_hashes(1), vec![tx.hash()]);
    assert_no_script_strike(&system, &tx);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_witness_budget_evicts_once_without_a_script_strike() {
    let (system, tx) = fixture();
    let mut source = MempoolCandidateSource::new(system.clone());
    let removed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let events = removed.clone();
    system.mempool().lock().transaction_removed = Some(Box::new(move |_, args| {
        events.lock().unwrap().push(args.reason);
    }));
    expired_witness(&mut source, DEFAULT_MEMPOOL_WITNESS_TIMEOUT);
    assert!(!system.mempool().lock().contains_key(&tx.hash()));
    assert!(source.proposal_candidate_hashes(1).is_empty());
    assert_eq!(
        *removed.lock().unwrap(),
        [TransactionRemovalReason::CapacityExceeded]
    );
    // Local eviction is final for this pool entry. A fresh submission still
    // gets normal admission and the same per-transaction deadline.
    assert_eq!(
        system.mempool().lock().try_add(
            tx.clone(),
            system.store_cache().data_cache(),
            system.settings()
        ),
        VerifyResult::Succeed
    );
    expired_witness(
        &mut source,
        DEFAULT_MEMPOOL_WITNESS_TIMEOUT + Duration::from_nanos(1),
    );
    assert_eq!(
        *removed.lock().unwrap(),
        [TransactionRemovalReason::CapacityExceeded; 2]
    );
    assert_no_script_strike(&system, &tx);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deterministic_witness_failure_still_counts_as_a_strike() {
    // Give admission and proposal different synthetic network IDs so that
    // the same custom witness first succeeds and then deterministically fails.
    let other = TEST_NETWORK + 1;
    let mut script = ScriptBuilder::new();
    script.emit_syscall("System.Runtime.GetNetwork").unwrap();
    script.emit_push_int(i64::from(other));
    script.emit_opcode(OpCode::NUMEQUAL);
    let (system, tx) = fixture_with_witness(script.to_array(), other);
    assert_eq!(
        verify_transaction(
            &tx,
            system.settings(),
            system.store_cache().data_cache(),
            None,
            &[]
        ),
        VerifyResult::Invalid
    );
    let mut source = MempoolCandidateSource::new(system.clone());
    assert!(source.proposal_candidate_hashes(1).is_empty());
    assert!(!system.mempool().lock().contains_key(&tx.hash()));
    assert!(
        system
            .tx_firewall()
            .record_script_anomaly_strike(
                script_sha256(tx.script()),
                "test",
                ConsensusActor::current_time_ms(),
                2
            )
            .is_some()
    );
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enforcing_an_existing_rule_does_not_score_a_witness_failure() {
    let (system, tx) = fixture();
    let mut source = MempoolCandidateSource::new(system.clone());
    let rule = BlacklistDimension::ScriptHash(script_sha256(tx.script()));
    let firewall = system.tx_firewall();
    firewall.blacklist(
        rule,
        60_000,
        "test",
        "manual",
        false,
        ConsensusActor::current_time_ms(),
    );
    assert!(source.proposal_candidate_hashes(1).is_empty());
    assert!(!system.mempool().lock().contains_key(&tx.hash()));
    assert!(firewall.unblacklist(&rule));
    assert_no_script_strike(&system, &tx);
    system.shutdown().await.unwrap();
}

fn assert_no_script_strike(system: &NeoSystem, tx: &Transaction) {
    let now = ConsensusActor::current_time_ms();
    let firewall = system.tx_firewall();
    let script = script_sha256(tx.script());
    // The first genuine strike must not reach the two-strike threshold.
    assert!(
        firewall
            .record_script_anomaly_strike(script, "test", now, 2)
            .is_none()
    );
    assert!(
        firewall
            .record_script_anomaly_strike(script, "test", now, 2)
            .is_some()
    );
}
