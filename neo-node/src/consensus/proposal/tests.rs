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

thread_local! {
    static DEFER_ONCE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn witness_gate() -> Result<(), VerifyResult> {
    if DEFER_ONCE.replace(false) {
        Err(VerifyResult::UnableToVerify)
    } else {
        Ok(())
    }
}

// A four-seat H1 round. The primary is seat 1. A backup has just received
// the listed transaction hashes but has not announced any preparation yet.
fn proposal_actor(system: &Arc<NeoSystem>, received: Option<Vec<UInt256>>) -> ConsensusActor {
    use neo_consensus::ConsensusContext;
    use neo_wallets::{KeyPair, Nep6Wallet};

    let seat = u8::from(received.is_none());
    let settings = system.settings();
    let wallet = Arc::new(Nep6Wallet::create(None, None, Arc::new(settings.clone())));
    wallet.create_account(&[seat + 1; 32]).unwrap();
    let mut actor = ConsensusActor::new(
        system.clone(),
        DbftSettings {
            recovery_logs: String::new(),
            ignore_recovery_logs: true,
            auto_start: false,
            network: settings.network,
            max_block_size: 1024 * 1024,
            max_block_system_fee: 900_000_000_000,
            exception_policy: neo_primitives::UnhandledExceptionPolicy::Continue,
            role: None,
            remote_signer: None,
        },
        wallet,
    );
    actor.validators = (1..=4)
        .map(|n| {
            KeyPair::from_private_key(&[n; 32])
                .unwrap()
                .get_public_key_point()
                .unwrap()
        })
        .collect();
    actor.validator_infos = actor
        .validators
        .iter()
        .enumerate()
        .map(|(index, key)| ValidatorInfo {
            index: index as u8,
            public_key: key.clone(),
            script_hash: Contract::create_signature_contract(key.clone()).script_hash(),
        })
        .collect();
    let prev_hash = system.context().genesis_block().hash();
    actor.my_index = Some(seat);
    actor.current_block_index = Some(1);
    actor.current_prev_hash = Some(prev_hash);
    let mut ctx = ConsensusContext::new(1, actor.validator_infos.clone(), Some(seat), None);
    if let Some(hashes) = received {
        ctx.prepare_request_received = true;
        ctx.preparation_hash = Some(UInt256::from([42; 32]));
        ctx.proposed_tx_hashes = hashes;
    }
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let mut service = ConsensusService::with_context(settings.network, ctx, Vec::new(), tx);
    service.set_signer(Some(actor.signer.clone()));
    service
        .resume(ConsensusActor::current_time_ms(), prev_hash, 0)
        .unwrap();
    actor.service = Some(service);
    actor.event_rx = Some(rx);
    actor
}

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
    let mut source = MempoolCandidateSource::new(system.clone()).unwrap();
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
    let mut source = MempoolCandidateSource::new(system.clone()).unwrap();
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
    let mut source = MempoolCandidateSource::new(Arc::clone(&system)).unwrap();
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
async fn busy_witness_skips_only_one_primary_candidate_and_does_not_cache_the_gap() {
    let (system, first) = fixture();
    let mut second = first.clone();
    second.set_nonce(first.nonce().wrapping_add(1));
    second.set_network_fee(first.network_fee() - 1000);
    assert_eq!(
        system.mempool().lock().try_add(
            second.clone(),
            system.store_cache().data_cache(),
            system.settings(),
        ),
        VerifyResult::Succeed
    );
    let mut actor = proposal_actor(&system, None);
    DEFER_ONCE.set(true);
    let (selected, _) = actor
        .select_or_reuse_candidate_template(2, &HashSet::new())
        .unwrap();
    assert_eq!(selected, [second.hash()]);
    assert!(system.mempool().lock().contains_key(&first.hash()));
    assert!(actor.candidate_template.is_none());
    let (selected, _) = actor
        .select_or_reuse_candidate_template(2, &HashSet::new())
        .unwrap();
    assert_eq!(selected, [first.hash(), second.hash()]);
    assert!(
        system
            .tx_firewall()
            .witness_bans(ConsensusActor::current_time_ms())
            .is_empty()
    );
    assert_no_script_strike(&system, &first);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_witness_keeps_a_candidate_that_lost_public_verification_during_selection() {
    let (system, tx) = fixture();
    let mut source = MempoolCandidateSource::new(system.clone()).unwrap();
    let mut samples = 0;
    DEFER_ONCE.set(true);
    let selected = source.collect_candidate_hashes(1, || {
        samples += 1;
        if samples == 2 {
            // After ordering but before checking the public pool, force the
            // same complete verification path used by a sealed candidate.
            system.mempool().lock().invalidate_all_transactions();
        }
        Instant::now()
    });
    assert!(selected.is_empty() && source.verification_deferred);
    assert!(matches!(
        system.mempool().lock().try_get_with_verified(&tx.hash()),
        Some((_, false))
    ));
    assert!(
        system
            .tx_firewall()
            .witness_bans(ConsensusActor::current_time_ms())
            .is_empty()
    );
    assert_no_script_strike(&system, &tx);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_witness_defers_the_backup_vote_without_refetch_or_rejection() {
    let (system, tx) = fixture();
    let hash = tx.hash();
    system.mempool().lock().invalidate_all_transactions();
    let mut actor = proposal_actor(&system, Some(vec![hash]));
    actor.missing_transactions = Some(HashSet::from([hash]));
    DEFER_ONCE.set(true);
    actor.try_prepare_response(ConsensusActor::current_time_ms());
    let ctx = actor.service.as_ref().unwrap().context();
    assert!(!ctx.transactions_available && !actor.proposal_rejected);
    assert!(ctx.change_views.is_empty() && ctx.rejected_tx_validators.is_empty());
    assert!(actor.event_rx.as_mut().unwrap().try_recv().is_err());
    assert!(actor.missing_transactions.is_none() && actor.proposal_fetches.is_empty());
    assert!(system.mempool().lock().contains_key(&hash));
    let absent = UInt256::from([3; 32]);
    let mut mixed = proposal_actor(&system, Some(vec![hash, absent]));
    DEFER_ONCE.set(true);
    mixed.try_prepare_response(ConsensusActor::current_time_ms());
    assert_eq!(mixed.missing_transactions, Some(HashSet::from([absent])));
    assert!(!mixed.proposal_fetches.contains_key(&hash));
    assert!(!mixed.proposal_rejected);
    assert!(
        system
            .tx_firewall()
            .witness_bans(ConsensusActor::current_time_ms())
            .is_empty()
    );
    actor.try_prepare_response(ConsensusActor::current_time_ms());
    let ctx = actor.service.as_ref().unwrap().context();
    assert!(ctx.transactions_available && ctx.prepare_responses.contains_key(&0));
    assert!(actor.proposal_transactions.contains_key(&hash));
    assert_no_script_strike(&system, &tx);
    system.shutdown().await.unwrap();
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proposal_snapshot_pressure_waits_for_readers_and_retries_only_the_active_round() {
    use neo_consensus::ConsensusEvent;
    use neo_storage::persistence::providers::{MdbxConfig, MdbxStoreProvider, TieringPolicy};

    let dir = tempfile::tempdir().unwrap();
    let mut config = MdbxConfig::default();
    config.storage.path = dir.path().to_owned();
    config.max_map_size = 256 * 1024 * 1024;
    config.growth_step = 16 * 1024 * 1024;
    config.max_readers = 8;
    config.tiering = TieringPolicy::InlineOnly;
    let system = NeoSystem::new(
        ProtocolSettings {
            network: TEST_NETWORK,
            seed_list: vec![],
            ..Default::default()
        },
        Some(Arc::new(MdbxStoreProvider::new(config))),
        Some(dir.path().to_string_lossy().into_owned()),
    )
    .unwrap();
    let mut primary = proposal_actor(&system, None);
    let mut stale = proposal_actor(&system, None);
    let absent = UInt256::from([17; 32]);
    let mut backup = proposal_actor(&system, Some(vec![absent]));
    let store = system.store();
    let readers: Vec<_> = (0..store.mdbx_stats().unwrap().readers_max)
        .map_while(|_| store.try_snapshot().ok())
        .collect();
    assert!(!readers.is_empty() && system.try_read_snapshot().is_err());
    assert!(system.time_per_block().is_err());
    assert!(system.max_valid_until_block_increment().is_err());
    assert!(system.max_traceable_blocks().is_err());

    for actor in [&mut primary, &mut stale] {
        actor
            .service
            .as_mut()
            .unwrap()
            .on_timer_tick(u64::MAX)
            .unwrap();
        let event = actor.event_rx.as_mut().unwrap().try_recv().unwrap();
        assert!(matches!(event, ConsensusEvent::RequestTransactions { .. }));
        actor.on_service_event(event).await;
        assert!(
            !actor
                .service
                .as_ref()
                .unwrap()
                .context()
                .prepare_request_received
        );
        assert!(actor.candidate_template.is_none());
        assert!(actor.event_rx.as_mut().unwrap().try_recv().is_err());
    }
    backup.try_prepare_response(ConsensusActor::current_time_ms());
    assert!(!backup.proposal_rejected && backup.missing_transactions.is_none());
    assert!(backup.event_rx.as_mut().unwrap().try_recv().is_err());
    drop(readers);
    assert!(system.time_per_block().is_ok());
    assert!(system.max_valid_until_block_increment().is_ok());
    assert!(system.max_traceable_blocks().is_ok());

    // A view transition can invalidate a request even before the actor sees
    // the next timer. Only the still-current primary should announce a block.
    stale.current_view += 1;
    stale.prewarm_candidate_template();
    assert!(stale.event_rx.as_mut().unwrap().try_recv().is_err());
    assert!(stale.pending_proposal_request.is_none());
    primary.prewarm_candidate_template();
    assert!(
        primary
            .service
            .as_ref()
            .unwrap()
            .context()
            .prepare_request_received
    );
    assert!(
        matches!(primary.event_rx.as_mut().unwrap().try_recv().unwrap(),
        ConsensusEvent::BroadcastMessage(payload)
            if payload.message_type == neo_consensus::ConsensusMessageType::PrepareRequest)
    );
    primary.prewarm_candidate_template();
    assert!(primary.event_rx.as_mut().unwrap().try_recv().is_err());
    assert!(primary.pending_proposal_request.is_none());
    backup.try_prepare_response(ConsensusActor::current_time_ms());
    assert!(
        backup
            .missing_transactions
            .as_ref()
            .unwrap()
            .contains(&absent)
    );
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
    let mut source = MempoolCandidateSource::new(system.clone()).unwrap();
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
    let mut source = MempoolCandidateSource::new(system.clone()).unwrap();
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
    let mut source = MempoolCandidateSource::new(system.clone()).unwrap();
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
