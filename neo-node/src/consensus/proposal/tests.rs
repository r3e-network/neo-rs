use super::*;
use neo_execution::ledger::verify_transaction;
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
    let mut clock = [
        end - PROPOSAL_BUILD_TIME_BUDGET,
        end - remaining,
        end - remaining,
    ]
    .into_iter();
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
    assert!(
        system
            .tx_firewall()
            .witness_bans(ConsensusActor::current_time_ms())
            .is_empty()
    );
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
    // A duplicate must be refused before repeating the same expensive work.
    assert_eq!(
        system.mempool().lock().try_add(
            tx.clone(),
            system.store_cache().data_cache(),
            system.settings()
        ),
        VerifyResult::UnableToVerify
    );
    // The original local deadline says nothing about the application script.
    assert_no_script_strike(&system, &tx);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_timeout_does_not_exclude_the_next_good_candidate_in_the_same_proposal() {
    let (system, first) = fixture();
    let mut other = first.clone();
    other.set_nonce(first.nonce().wrapping_add(1));
    other.set_network_fee(first.network_fee() - 1000);
    assert_eq!(
        system.mempool().lock().try_add(
            other.clone(),
            system.store_cache().data_cache(),
            system.settings()
        ),
        VerifyResult::Succeed
    );
    let mut source = MempoolCandidateSource::new(Arc::clone(&system));
    let now = Instant::now();
    let mut clock = [
        now - Duration::from_millis(100),
        now - DEFAULT_MEMPOOL_WITNESS_TIMEOUT,
        now - DEFAULT_MEMPOOL_WITNESS_TIMEOUT,
        now,
        now,
    ]
    .into_iter();
    assert_eq!(
        source.collect_candidate_hashes(2, || clock.next().unwrap()),
        vec![other.hash()]
    );
    assert_eq!(
        system
            .tx_firewall()
            .witness_bans(ConsensusActor::current_time_ms())[0]
            .tx_hash,
        first.hash()
    );
    assert_eq!(source.proposal_candidate_hashes(2), vec![other.hash()]);
    assert!(!system.mempool().lock().contains_key(&first.hash()));
    assert_no_script_strike(&system, &first);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unverified_candidates_obey_the_vm_budget_but_canonical_checks_remain_untimed() {
    let (system, tx) = fixture();
    let snapshot = system.store_cache();
    assert_eq!(
        verify_candidate(
            &tx,
            system.settings(),
            snapshot.data_cache(),
            &TransactionVerificationContext::new(),
            Instant::now()
        ),
        VerifyResult::LocalFailure
    );
    assert_eq!(
        verify_transaction(&tx, system.settings(), snapshot.data_cache(), None, &[]),
        VerifyResult::Succeed
    );
    drop(snapshot);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proposal_timeout_allows_retry_only_after_a_local_release() {
    let (system, tx) = fixture();
    let mut source = MempoolCandidateSource::new(system.clone());
    assert_eq!(source.proposal_candidate_hashes(1), vec![tx.hash()]);
    expired_witness(
        &mut source,
        DEFAULT_MEMPOOL_WITNESS_TIMEOUT + Duration::from_nanos(1),
    );
    assert!(!system.mempool().lock().contains_key(&tx.hash()));
    let fw = system.tx_firewall();
    let now = ConsensusActor::current_time_ms();
    let ban = fw.witness_bans(now).pop().unwrap();
    assert_eq!(ban.stage, "proposal");
    assert_eq!(ban.tx_hash, tx.hash());
    assert!(!fw.is_tx_hash_blacklisted(&tx.hash(), now));
    // Canonical verification is independent of this node's private cooldown.
    assert_eq!(
        verify_transaction(
            &tx,
            system.settings(),
            system.store_cache().data_cache(),
            None,
            &[]
        ),
        VerifyResult::Succeed
    );
    assert!(fw.release_witness_ban(&tx.hash(), ban.id, now));
    assert!(!system.mempool().lock().contains_key(&tx.hash()));
    assert_eq!(
        system.mempool().lock().try_add(
            tx.clone(),
            system.store_cache().data_cache(),
            system.settings()
        ),
        VerifyResult::Succeed
    );
    assert_eq!(source.proposal_candidate_hashes(1), vec![tx.hash()]);
    assert_no_script_strike(&system, &tx);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_eviction_does_not_drop_a_replacement_with_different_witnesses() {
    let (system, tx) = fixture();
    let mut stale = tx.clone();
    stale.set_witnesses(vec![Witness::new()]);
    assert_eq!(tx.hash(), stale.hash());
    evict_reviewed(
        &mut system.mempool().lock(),
        &stale,
        TransactionRemovalReason::CapacityExceeded,
    );
    assert!(system.mempool().lock().contains_key(&tx.hash()));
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
