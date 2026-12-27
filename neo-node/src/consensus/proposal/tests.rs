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

mod read_delay;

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

// Change only the persisted view. The running worker, its cached observations
// and the pool revision deliberately still describe the original H1 round.
fn set_snapshot_parent(system: &NeoSystem, index: u32, hash: UInt256) {
    let ledger = LedgerContract::new();
    let (key, item) = ledger.encode_current_block_entry(&hash, index).unwrap();
    let mut store = system.context().store_snapshot_cache();
    store.try_update(key, item).unwrap();
    store.try_commit().unwrap();
    drop(store);
    let view = system.try_read_snapshot().unwrap();
    assert_eq!(ledger.current_index(&view).unwrap(), index);
    assert_eq!(ledger.current_hash(&view).unwrap(), hash);
}

// The single instruction witness succeeds without a deadline. A fixed
// proposal clock can then exercise the real VM timeout without a slow script.
fn fixture() -> (Arc<NeoSystem>, Transaction) {
    fixture_with_witness(vec![OpCode::PUSH1.byte()], TEST_NETWORK)
}

fn candidate_source(system: &Arc<NeoSystem>) -> MempoolCandidateSource {
    let round = (1, system.context().genesis_block().hash());
    MempoolCandidateSource::new(Arc::clone(system), round).unwrap()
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

fn primary_with_transaction(
    dir: &tempfile::TempDir,
    delay_ms: u64,
) -> (
    ConsensusActor,
    Transaction,
    tokio::sync::mpsc::Receiver<neo_consensus::ConsensusEvent>,
) {
    let (system, tx) = fixture();
    let mut actor = crate::consensus::tests::idle_actor_on(system, dir);
    let validators = ProtocolSettings::testnet()
        .standby_validators()
        .into_iter()
        .enumerate()
        .map(|(index, key)| ValidatorInfo {
            index: index as u8,
            script_hash: NativeHelpers::get_bft_address(std::slice::from_ref(&key)),
            public_key: key,
        })
        .collect();
    let (out, rx) = tokio::sync::mpsc::channel(8);
    let mut service = ConsensusService::new(TEST_NETWORK, validators, Some(1), vec![], out);
    service.set_expected_block_time(delay_ms);
    service.set_max_transactions_per_block(
        actor.system.settings().max_transactions_per_block as usize,
    );
    let parent = actor.system.context().genesis_block().hash();
    service
        .start(1, ConsensusActor::current_time_ms(), parent, 0)
        .unwrap();
    actor.service = Some(service);
    actor.current_prev_hash = Some(parent);
    actor.my_index = Some(1);
    actor.current_block_index = Some(1);
    (actor, tx, rx)
}

#[tokio::test(start_paused = true)]
async fn prewarm_runs_before_a_subsecond_deadline_without_proposing() {
    // Observe the actual selection loop via removal of a blocked candidate.
    // No PrepareRequest, signature or relay should be needed to observe it.
    let dir = tempfile::tempdir().unwrap();
    let (actor, tx, mut requests) = primary_with_transaction(&dir, 950);
    let system = actor.system.clone();
    let (sender, mut removed) = tokio::sync::mpsc::unbounded_channel();
    system.mempool().lock().transaction_removed = Some(Box::new(move |_, args| {
        let _ = sender.send(args.reason);
    }));
    system.tx_firewall().blacklist(
        BlacklistDimension::ScriptHash(script_sha256(tx.script())),
        60_000,
        "test",
        "manual",
        false,
        ConsensusActor::current_time_ms(),
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    let start = tokio::time::Instant::now();
    let watch = async {
        let result = tokio::time::timeout(Duration::from_millis(825), removed.recv()).await;
        cancel.cancel();
        assert!(start.elapsed() <= Duration::from_millis(455));
        assert_eq!(
            result.unwrap(),
            Some(TransactionRemovalReason::NoLongerValid)
        );
        assert!(requests.try_recv().is_err());
    };
    tokio::join!(actor.run(cancel.clone(), false), watch);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prewarm_reuses_the_transaction_allocation_only_if_still_valid() {
    for changed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut actor, tx, mut events) = primary_with_transaction(&dir, 3_000);
        actor.prewarm_candidate_template();
        let template = actor.candidate_template.as_ref().unwrap();
        let max_count = template.max_count;
        assert_eq!(template.hashes, [tx.hash()]);
        let allocation = std::ptr::from_ref(template.transactions.get(&tx.hash()).unwrap());
        assert!(events.try_recv().is_err());
        actor.propose_transactions(max_count);
        assert!(actor.proposal_transactions.is_empty());
        assert!(actor.candidate_template.is_some());
        let service = actor.service.as_mut().unwrap();
        let due = service.primary_deadline_ms().unwrap();
        assert!(!service.context().proposal_requested());
        assert!(!service.context().prepare_request_received);
        if changed {
            actor.system.tx_firewall().blacklist(
                BlacklistDimension::ScriptHash(script_sha256(tx.script())),
                60_000,
                "test",
                "manual",
                false,
                ConsensusActor::current_time_ms(),
            );
        }
        service.on_timer_tick(due).unwrap();
        assert!(matches!(
            events.try_recv(),
            Ok(neo_consensus::ConsensusEvent::RequestTransactions { block_index: 1, .. })
        ));
        actor.propose_transactions(max_count);
        assert!(actor.candidate_template.is_none());
        if changed {
            assert!(actor.proposal_transactions.is_empty());
        } else {
            assert_eq!(
                std::ptr::from_ref(actor.proposal_transactions.get(&tx.hash()).unwrap()),
                allocation
            );
        }
        actor.system.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prewarm_reorders_a_full_block_for_a_late_priority_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let (mut actor, base, mut events) = primary_with_transaction(&dir, 30_000);
    let system = actor.system.clone();
    let count = system.settings().max_transactions_per_block;
    let limit = count as usize;
    let add = |nonce, fee| {
        let mut tx = base.clone();
        tx.set_nonce(nonce);
        tx.set_network_fee(fee);
        let hash = tx.hash();
        assert_eq!(
            system.mempool().lock().try_add(
                tx,
                system.store_cache().data_cache(),
                system.settings(),
            ),
            VerifyResult::Succeed
        );
        hash
    };
    // The first transaction is already in the fixture pool. Keep all fees
    // within the sender's balance, including the two late arrivals.
    for nonce in 1..count {
        add(nonce, 500_000);
    }
    actor.prewarm_candidate_template();
    let first = actor.candidate_template.as_ref().unwrap();
    assert_eq!(first.hashes.len(), limit);
    let previous = first.hashes.clone();
    let tail = add(count, 300_000);
    let unchanged = actor
        .take_or_build_template(limit, HashSet::new(), TemplateUse::Dispatch)
        .unwrap();
    assert_eq!(unchanged.hashes, previous);
    actor.candidate_template = Some(unchanged);

    let priority = add(count + 1, 110_000_000);
    assert!(events.try_recv().is_err());
    let refreshed = actor
        .take_or_build_template(limit, HashSet::new(), TemplateUse::Dispatch)
        .unwrap();
    let fresh = actor
        .take_or_build_template(limit, HashSet::new(), TemplateUse::Dispatch)
        .unwrap();
    assert_eq!(refreshed.hashes, fresh.hashes);
    assert_eq!(refreshed.hashes.len(), limit);
    assert_eq!(refreshed.hashes.first(), Some(&priority));
    assert!(!refreshed.hashes.contains(&tail));
    assert!(events.try_recv().is_err());
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prewarm_disarms_on_reset_or_short_round_and_refreshes_after_pool_changes() {
    let dir = tempfile::tempdir().unwrap();
    let (mut actor, tx, mut requests) = primary_with_transaction(&dir, 3_000);
    actor.prewarm_candidate_template();
    assert!(actor.candidate_template.is_some());
    actor.reset_round_state();
    assert!(actor.candidate_template.is_none());
    actor.prewarm_candidate_template();
    let limit = actor.candidate_template.as_ref().unwrap().max_count;
    let pool = actor.system.mempool();
    assert!(
        pool.lock()
            .evict_transaction(&tx.hash(), TransactionRemovalReason::CapacityExceeded)
    );
    let empty = actor
        .take_or_build_template(limit, HashSet::new(), TemplateUse::Dispatch)
        .unwrap();
    assert!(empty.hashes.is_empty());
    actor.candidate_template = Some(empty);
    let cache = actor.system.store_cache();
    assert_eq!(
        pool.lock()
            .try_add(tx.clone(), cache.data_cache(), actor.system.settings()),
        VerifyResult::Succeed
    );
    let restored = actor
        .take_or_build_template(limit, HashSet::new(), TemplateUse::Dispatch)
        .unwrap();
    assert_eq!(restored.hashes, [tx.hash()]);
    actor.candidate_template = Some(restored);
    let rejected = actor
        .take_or_build_template(limit, HashSet::from([tx.hash()]), TemplateUse::Dispatch)
        .unwrap();
    assert!(rejected.hashes.is_empty());
    let service = actor.service.as_mut().unwrap();
    service.set_expected_block_time(100);
    service
        .start(
            1,
            ConsensusActor::current_time_ms(),
            actor.current_prev_hash.unwrap(),
            0,
        )
        .unwrap();
    actor.prewarm_candidate_template();
    assert!(actor.candidate_template.is_none());
    assert!(requests.try_recv().is_err());
    actor.system.shutdown().await.unwrap();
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
    let mut source = candidate_source(&system);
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
    let mut source = candidate_source(&system);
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
    let mut source = candidate_source(&system);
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
async fn later_ledger_read_error_defers_selection_but_finishes_witness_timeout_eviction() {
    let (system, first) = fixture();
    let pool = system.mempool();
    let [valid, other, untouched] = [1u32, 2, 3].map(|n| {
        let mut tx = first.clone();
        tx.set_nonce(first.nonce().wrapping_add(n));
        tx.set_network_fee(first.network_fee() - i64::from(n) * 1_000);
        assert_eq!(
            pool.lock().try_add(
                tx.clone(),
                system.store_cache().data_cache(),
                system.settings()
            ),
            VerifyResult::Succeed
        );
        tx.hash()
    });
    let remaining = [valid, other, untouched];
    assert!(
        pool.lock()
            .top_verified_hashes_match(&[first.hash(), valid, other, untouched])
    );

    // The parent and one later candidate are readable. Only the third
    // transaction's ledger row is incomplete in this local snapshot.
    let key = LedgerContract::new().transaction_storage_key(&other);
    {
        let mut store = system.context().store_snapshot_cache();
        store
            .try_update(key.clone(), StorageItem::from_bytes(vec![0x41]))
            .unwrap();
        store.try_commit().unwrap();
    }
    let mut source = candidate_source(&system);
    let now = Instant::now();
    let mut clock = [
        now - Duration::from_millis(100),
        now - DEFAULT_MEMPOOL_WITNESS_TIMEOUT,
        now - DEFAULT_MEMPOOL_WITNESS_TIMEOUT,
        now,
        now,
        now,
    ]
    .into_iter();
    // A previous read from this source must not supply a body on failure.
    let cached = pool.lock().try_get_with_verified(&valid).unwrap().0;
    source.by_hash.insert(valid, cached);
    let hashes = source.collect_candidate_hashes(4, || clock.next().unwrap());
    assert!(source.ledger_read_failed);
    assert!(hashes.is_empty() && source.by_hash.is_empty());
    drop(source);

    let bans = system
        .tx_firewall()
        .witness_bans(ConsensusActor::current_time_ms());
    assert_eq!(bans.len(), 1);
    assert_eq!(bans[0].tx_hash, first.hash());
    assert_eq!(bans[0].hits, 0);
    assert!(!pool.lock().contains_key(&first.hash()));
    assert!(pool.lock().top_verified_hashes_match(&remaining));
    {
        let mut store = system.context().store_snapshot_cache();
        store.try_delete(key).unwrap();
        store.try_commit().unwrap();
    }
    assert_eq!(
        candidate_source(&system).proposal_candidate_hashes(4),
        remaining
    );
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
    let selected = actor
        .take_or_build_template(2, HashSet::new(), TemplateUse::Dispatch)
        .unwrap()
        .hashes;
    assert_eq!(selected, [second.hash()]);
    assert!(system.mempool().lock().contains_key(&first.hash()));
    assert!(actor.candidate_template.is_none());
    let selected = actor
        .take_or_build_template(2, HashSet::new(), TemplateUse::Dispatch)
        .unwrap()
        .hashes;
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
    let mut source = candidate_source(&system);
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

async fn tick_at_primary_retry(actor: &mut ConsensusActor) {
    let retry_at = actor.pending_proposal_request.unwrap().retry_at.unwrap();
    tokio::time::sleep_until(retry_at).await;
    actor.on_timer_tick();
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
    stale.on_timer_tick();
    assert!(stale.event_rx.as_mut().unwrap().try_recv().is_err());
    assert!(stale.pending_proposal_request.is_none());
    tick_at_primary_retry(&mut primary).await;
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
    primary.on_timer_tick();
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

#[tokio::test(start_paused = true)]
async fn pending_primary_retries_on_the_actor_timer_without_a_second_prewarm() {
    exercise_pending_primary_retry(false).await;
}

#[tokio::test(start_paused = true)]
async fn early_watchdog_tick_preserves_the_primary_snapshot_retry_deadline() {
    exercise_pending_primary_retry(true).await;
}

async fn exercise_pending_primary_retry(early_tick: bool) {
    use neo_consensus::ConsensusEvent;
    let (system, tx) = fixture();
    let mut actor = proposal_actor(&system, None);
    let parent = actor.current_prev_hash.unwrap();
    actor
        .service
        .as_mut()
        .unwrap()
        .on_timer_tick(u64::MAX)
        .unwrap();
    let mut events = actor.event_rx.take().unwrap();
    let request = events.try_recv().unwrap();
    set_snapshot_parent(&system, 0, UInt256::from([0xA7; 32]));
    let start = tokio::time::Instant::now();
    actor.on_service_event(request).await;
    assert!(actor.pending_proposal_request.is_some());
    assert!(
        actor
            .service
            .as_ref()
            .unwrap()
            .primary_deadline_ms()
            .is_none()
    );
    if early_tick {
        // The one-second watchdog can fall between a missed snapshot and
        // the dedicated 25 ms wake. The original parent is still unavailable.
        tokio::time::advance(Duration::from_millis(5)).await;
        actor.on_timer_tick();
        tokio::time::advance(Duration::from_millis(15)).await;
    }
    set_snapshot_parent(&system, 0, parent);
    actor.prewarm_candidate_template();
    assert!(actor.pending_proposal_request.is_some());
    assert!(events.try_recv().is_err());

    let cancel = tokio_util::sync::CancellationToken::new();
    let watch = async {
        let event = tokio::time::timeout(Duration::from_millis(800), events.recv()).await;
        cancel.cancel();
        assert!((25..=26).contains(&start.elapsed().as_millis()));
        let Some(ConsensusEvent::BroadcastMessage(payload)) = event.unwrap() else {
            panic!("expected a single primary proposal before the watchdog tick");
        };
        assert_eq!(
            payload.message_type,
            neo_consensus::ConsensusMessageType::PrepareRequest
        );
        assert_eq!(prepare_message(&payload).transaction_hashes, [tx.hash()]);
        assert!(events.try_recv().is_err());
    };
    tokio::join!(actor.run(cancel.clone(), false), watch);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proposal_parent_mismatch_defers_cached_primary_until_original_view_returns() {
    let (system, tx) = fixture();
    let mut actor = proposal_actor(&system, None);
    let parent = actor.current_prev_hash.unwrap();
    let service = actor.service.as_mut().unwrap();
    service.on_timer_tick(u64::MAX).unwrap();
    let count = service.context().max_transactions_per_block;
    let request = actor.event_rx.as_mut().unwrap().try_recv().unwrap();
    let template = actor
        .take_or_build_template(count, HashSet::new(), TemplateUse::Prewarm)
        .unwrap();
    assert_eq!(template.hashes, [tx.hash()]);
    actor.candidate_template = Some(template);

    set_snapshot_parent(&system, 0, UInt256::from([0xA7; 32]));
    actor.on_service_event(request).await;
    assert_eq!(
        actor.pending_proposal_request.map(|p| p.max_count),
        Some(count)
    );
    assert!(actor.candidate_template.is_none());
    assert!(actor.event_rx.as_mut().unwrap().try_recv().is_err());
    set_snapshot_parent(&system, 1, parent);
    tick_at_primary_retry(&mut actor).await;
    assert!(actor.pending_proposal_request.unwrap().retry_at.is_none());
    assert_eq!(
        actor.pending_proposal_request.map(|p| p.max_count),
        Some(count)
    );
    assert!(actor.event_rx.as_mut().unwrap().try_recv().is_err());
    assert!(system.mempool().lock().contains_key(&tx.hash()));

    set_snapshot_parent(&system, 0, parent);
    actor.on_timer_tick();
    let ctx = actor.service.as_ref().unwrap().context();
    assert!(ctx.prepare_request_received);
    assert_eq!(ctx.proposed_tx_hashes, [tx.hash()]);
    assert!(actor.pending_proposal_request.is_none());
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn full_proposal_template_follows_replaced_witnesses_on_an_unchanged_hash() {
    let (system, original) = fixture();
    let mut actor = proposal_actor(&system, None);
    let hash = original.hash();
    let select = |actor: &mut ConsensusActor| {
        let template = actor
            .take_or_build_template(1, HashSet::new(), TemplateUse::Prewarm)
            .unwrap();
        assert_eq!(template.hashes, [hash]);
        let body = template.transactions[&hash].clone();
        actor.candidate_template = Some(template);
        body
    };
    assert_eq!(select(&mut actor).witnesses(), original.witnesses());

    // Ordinary churn below the cap should still reuse the verified prefix.
    let pool = system.mempool();
    let state = system.store_cache();
    let admit = |tx| {
        pool.lock()
            .try_add(tx, state.data_cache(), system.settings())
    };
    let mut tail = original.clone();
    tail.set_network_fee(original.network_fee() / 2);
    assert_eq!(admit(tail), VerifyResult::Succeed);
    DEFER_ONCE.set(true);
    assert_eq!(select(&mut actor).witnesses(), original.witnesses());
    assert!(DEFER_ONCE.replace(false), "tail churn re-ran verification");

    // A different, independently accepted invocation of the same PUSH1
    // witness keeps its unsigned hash and its position in the priority list.
    let mut next = original.clone();
    next.set_witnesses(vec![Witness::new_with_scripts(
        vec![OpCode::NOP.byte()],
        vec![OpCode::PUSH1.byte()],
    )]);
    assert_eq!(next.hash(), hash);
    assert_ne!(next.witnesses(), original.witnesses());
    assert!(
        pool.lock()
            .evict_transaction(&hash, TransactionRemovalReason::CapacityExceeded)
    );
    assert_eq!(admit(next.clone()), VerifyResult::Succeed);
    assert!(pool.lock().top_verified_hashes_match(&[hash]));
    let body = select(&mut actor);
    assert_eq!(body.witnesses(), next.witnesses());
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proposal_parent_change_invalidates_same_height_template_even_without_pool_churn() {
    let (system, tx) = fixture();
    let mut actor = proposal_actor(&system, None);
    let select = |actor: &mut ConsensusActor| {
        actor.take_or_build_template(1, HashSet::new(), TemplateUse::Prewarm)
    };
    let template = select(&mut actor).unwrap();
    assert_eq!(template.hashes, [tx.hash()]);
    actor.candidate_template = Some(template);
    let other = UInt256::from([0x26; 32]);
    set_snapshot_parent(&system, 0, other);
    actor.current_prev_hash = Some(other);
    actor
        .service
        .as_mut()
        .unwrap()
        .resume(ConsensusActor::current_time_ms(), other, 0)
        .unwrap();
    // A fresh check will see the busy gate. A cached answer cannot.
    DEFER_ONCE.set(true);
    assert!(select(&mut actor).is_none());
    assert!(actor.candidate_template.is_none());
    assert_eq!(select(&mut actor).unwrap().hashes, [tx.hash()]);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proposal_parent_mismatch_neither_votes_nor_rejects_backup_transactions() {
    let (system, tx) = fixture();
    system.mempool().lock().invalidate_all_transactions();
    let parent = system.context().genesis_block().hash();
    for hashes in [vec![tx.hash()], vec![]] {
        let mut actor = proposal_actor(&system, Some(hashes));
        for (height, hash) in [
            (tx.valid_until_block(), parent),
            (0, UInt256::from([0x71; 32])),
        ] {
            set_snapshot_parent(&system, height, hash);
            actor.try_prepare_response(ConsensusActor::current_time_ms());
            let ctx = actor.service.as_ref().unwrap().context();
            assert!(!ctx.transactions_available && !actor.proposal_rejected);
            assert!(ctx.rejected_tx_validators.is_empty() && ctx.change_views.is_empty());
            assert!(actor.event_rx.as_mut().unwrap().try_recv().is_err());
            assert!(actor.proposal_fetches.is_empty());
        }
        set_snapshot_parent(&system, 0, parent);
        actor.try_prepare_response(ConsensusActor::current_time_ms());
        let ctx = actor.service.as_ref().unwrap().context();
        assert!(ctx.transactions_available && ctx.prepare_responses.contains_key(&0));
    }
    assert!(system.mempool().lock().contains_key(&tx.hash()));
    assert_no_script_strike(&system, &tx);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proposal_parent_ledger_read_error_defers_selection_and_response_until_restored() {
    let (system, tx) = fixture();
    let mut primary = proposal_actor(&system, None);
    let mut backup = proposal_actor(&system, Some(vec![tx.hash()]));
    let ledger = LedgerContract::new();
    let key = ledger.transaction_storage_key(&tx.hash());
    {
        let mut store = system.context().store_snapshot_cache();
        // A truncated local ledger row, with the correct parent still readable.
        store
            .try_update(key.clone(), StorageItem::from_bytes(vec![0x41]))
            .unwrap();
        store.try_commit().unwrap();
    }
    assert!(
        ledger
            .contains_transaction(&system.try_read_snapshot().unwrap(), &tx.hash())
            .is_err()
    );
    primary
        .service
        .as_mut()
        .unwrap()
        .on_timer_tick(u64::MAX)
        .unwrap();
    let request = primary.event_rx.as_mut().unwrap().try_recv().unwrap();
    primary.on_service_event(request).await;
    backup.try_prepare_response(ConsensusActor::current_time_ms());
    assert!(primary.pending_proposal_request.is_some() && primary.candidate_template.is_none());
    assert!(!backup.proposal_rejected && backup.proposal_fetches.is_empty());
    for actor in [&mut primary, &mut backup] {
        assert!(actor.event_rx.as_mut().unwrap().try_recv().is_err());
        assert!(
            actor
                .service
                .as_ref()
                .unwrap()
                .context()
                .change_views
                .is_empty()
        );
    }
    {
        let mut store = system.context().store_snapshot_cache();
        store.try_delete(key).unwrap();
        store.try_commit().unwrap();
    }
    tick_at_primary_retry(&mut primary).await;
    backup.try_prepare_response(ConsensusActor::current_time_ms());
    assert_eq!(
        primary
            .service
            .as_ref()
            .unwrap()
            .context()
            .proposed_tx_hashes,
        [tx.hash()]
    );
    assert!(
        backup
            .service
            .as_ref()
            .unwrap()
            .context()
            .prepare_responses
            .contains_key(&0)
    );
    system.shutdown().await.unwrap();
}

async fn prepare_request(
    system: &Arc<NeoSystem>,
    tx: &Transaction,
) -> (ConsensusActor, ConsensusPayload) {
    use neo_consensus::ConsensusEvent;
    let mut actor = proposal_actor(system, None);
    actor
        .service
        .as_mut()
        .unwrap()
        .on_timer_tick(u64::MAX)
        .unwrap();
    let request = actor.event_rx.as_mut().unwrap().try_recv().unwrap();
    actor.on_service_event(request).await;
    let ConsensusEvent::BroadcastMessage(payload) =
        actor.event_rx.as_mut().unwrap().try_recv().unwrap()
    else {
        panic!("expected signed proposal");
    };
    assert_eq!(
        payload.message_type,
        neo_consensus::ConsensusMessageType::PrepareRequest
    );
    assert_eq!(
        actor.service.as_ref().unwrap().context().proposed_tx_hashes,
        [tx.hash()]
    );
    assert_eq!(
        actor.proposal_transactions[&tx.hash()].witnesses(),
        tx.witnesses()
    );
    (actor, payload)
}

// GetInstance is a FIFO barrier on the same mailbox as the sends. Inspect
// exactly the items queued after the original signed message, with no sleeps.
async fn reveal(actor: &mut ConsensusActor, payload: ConsensusPayload) -> Vec<Vec<u8>> {
    use neo_p2p::p2p::local_node::{BroadcastEvent, RelayInventory};
    let node = actor.system.local_node_handle();
    let state = node.local_node_state().await.unwrap();
    let mut config = state.config();
    config.broadcast_history_limit = 64;
    state.apply_channels_config(&config);
    let start = state.broadcast_history().len();
    let signed =
        RelayInventory::Extensible(actor.build_extensible_payload(&payload).unwrap()).to_bytes();
    actor.broadcast_consensus_message(payload).await;
    let events = node.local_node_state().await.unwrap().broadcast_history();
    let mut direct = events
        .into_iter()
        .skip(start)
        .filter_map(|event| match event {
            BroadcastEvent::Direct(bytes) => Some(bytes),
            _ => None,
        });
    assert_eq!(direct.next().as_ref(), Some(&signed));
    direct.collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proposal_reveal_refills_only_on_matching_parent_and_keeps_the_selected_body() {
    for matched in [true, false] {
        let (system, tx) = fixture();
        let (mut actor, payload) = prepare_request(&system, &tx).await;
        assert!(system.mempool().lock().try_remove_verified_tx(&tx.hash()));
        if !matched {
            set_snapshot_parent(&system, 0, UInt256::from([0x81; 32]));
        }
        let bytes = tx.try_to_bytes().unwrap();
        assert_eq!(
            reveal(&mut actor, payload).await,
            std::slice::from_ref(&bytes)
        );
        assert_eq!(
            actor.proposal_transactions[&tx.hash()]
                .try_to_bytes()
                .unwrap(),
            bytes
        );
        assert_eq!(system.mempool().lock().contains_key(&tx.hash()), matched);
        system.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proposal_reveal_checks_new_witness_ban_before_public_inv_or_direct_send() {
    for public in [true, false] {
        let (system, tx) = fixture();
        let (mut actor, payload) = prepare_request(&system, &tx).await;
        if !public {
            assert!(system.mempool().lock().try_remove_verified_tx(&tx.hash()));
        }
        let now = ConsensusActor::current_time_ms();
        let firewall = system.tx_firewall();
        let ban = firewall
            .record_witness_timeout(&tx, WitnessPhase::Proposal, now)
            .unwrap();
        assert!(reveal(&mut actor, payload).await.is_empty());
        assert_eq!(system.mempool().lock().contains_key(&tx.hash()), public);
        assert_eq!(firewall.witness_bans(now)[0].hits, ban.hits);
        assert!(actor.proposal_transactions.contains_key(&tx.hash()));
        system.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proposal_reveal_observes_hash_ban_even_without_a_local_body() {
    let (system, tx) = fixture();
    let (mut actor, payload) = prepare_request(&system, &tx).await;
    assert!(system.mempool().lock().try_remove_verified_tx(&tx.hash()));
    actor.proposal_transactions.clear();
    system.tx_firewall().blacklist(
        BlacklistDimension::TxHash(tx.hash()),
        60_000,
        "test",
        "manual",
        false,
        ConsensusActor::current_time_ms(),
    );
    assert!(reveal(&mut actor, payload).await.is_empty());
    system.shutdown().await.unwrap();
}

fn prepare_message(payload: &ConsensusPayload) -> neo_consensus::messages::PrepareRequestMessage {
    neo_consensus::messages::PrepareRequestMessage::deserialize_body(
        &payload.data,
        payload.block_index,
        payload.view_number,
        payload.validator_index,
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proposal_reveal_spent_budget_only_sends_the_previously_approved_body() {
    use neo_p2p::p2p::local_node::BroadcastEvent;

    let (system, tx) = fixture();
    let (mut actor, payload) = prepare_request(&system, &tx).await;
    let node = system.local_node_handle();
    let state = node.local_node_state().await.unwrap();
    let mut config = state.config();
    config.broadcast_history_limit = 64;
    state.apply_channels_config(&config);
    let pool = system.mempool();
    assert!(pool.lock().try_remove_verified_tx(&tx.hash()));
    let plan = actor.stage_prepare_reveals(prepare_message(&payload), Instant::now());
    actor.send_prepare_reveals(
        plan,
        #[cfg(feature = "tee")]
        None,
    );
    assert!(!pool.lock().contains_key(&tx.hash()));
    let events = node.local_node_state().await.unwrap().broadcast_history();
    assert!(
        matches!(events.as_slice(), [BroadcastEvent::Direct(bytes)] if bytes == &tx.to_bytes())
    );

    // Without the approved body, the mere presence of an unverified
    // transaction in the pool must not authorize an Inv or direct send.
    actor.proposal_transactions.clear();
    assert_eq!(
        pool.lock().try_add(
            tx.clone(),
            system.store_cache().data_cache(),
            system.settings()
        ),
        VerifyResult::Succeed
    );
    pool.lock().invalidate_all_transactions();
    let plan = actor.stage_prepare_reveals(prepare_message(&payload), Instant::now());
    actor.send_prepare_reveals(
        plan,
        #[cfg(feature = "tee")]
        None,
    );
    assert_eq!(
        node.local_node_state()
            .await
            .unwrap()
            .broadcast_history()
            .len(),
        events.len()
    );
    assert!(matches!(
        pool.lock().try_get_with_verified(&tx.hash()),
        Some((_, false))
    ));
    assert!(
        system
            .tx_firewall()
            .witness_bans(ConsensusActor::current_time_ms())
            .is_empty()
    );
    system.shutdown().await.unwrap();
}

#[cfg(all(feature = "tee", not(feature = "tee-sgx")))]
#[tokio::test]
async fn proposal_reveal_tee_keeps_the_original_until_public_copy_and_send_both_succeed() {
    use crate::keystore::tee_integration::{PrivacyEncryption, TeeRuntime};

    let (system, tx) = fixture();
    let (actor, payload) = prepare_request(&system, &tx).await;
    let temp = tempfile::tempdir().unwrap();
    let runtime = TeeRuntime::with_privacy(
        temp.path().to_path_buf(),
        "fcfs",
        1000,
        PrivacyEncryption::TeeSealedKey,
    )
    .unwrap();
    let key = tx.hash().to_array();
    let bytes = tx.try_to_bytes().unwrap();
    runtime
        .mempool
        .add_transaction(
            key,
            bytes.clone(),
            tx.network_fee(),
            tx.system_fee(),
            tx.signers()[0].account.to_array(),
        )
        .unwrap();
    assert_eq!(runtime.mempool.resolve_pending().resolved, 1);
    let node = system.local_node_handle();
    let pool = system.mempool();
    assert!(pool.lock().try_remove_verified_tx(&tx.hash()));
    for (refill, queue_full) in [(false, false), (true, true), (true, false)] {
        let request = prepare_message(&payload);
        let deadline = if refill {
            Instant::now() + Duration::from_secs(1)
        } else {
            Instant::now()
        };
        let plan = actor.stage_prepare_reveals(request, deadline);
        assert_eq!(pool.lock().contains_key(&tx.hash()), refill);
        // A FIFO barrier and a current-thread runtime keep the mailbox stable
        // while the real send is attempted against a full queue.
        node.local_node_state().await.unwrap();
        let sender = node.sender();
        let blocked = queue_full.then(|| sender.try_reserve_many(sender.capacity()).unwrap());
        let before = sender.capacity();
        actor.send_prepare_reveals(plan, Some(&runtime));
        assert_eq!(before - sender.capacity(), usize::from(!queue_full));
        drop(blocked);
        if !refill || queue_full {
            assert_eq!(
                runtime.mempool.get_ordered_transactions(1),
                [(key, bytes.clone())]
            );
        } else {
            assert!(runtime.mempool.get_ordered_transactions(1).is_empty());
        }
        if queue_full {
            assert!(pool.lock().try_remove_verified_tx(&tx.hash()));
        }
    }
    runtime.shutdown().unwrap();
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
    let mut source = candidate_source(&system);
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
    let mut source = candidate_source(&system);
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
    let mut source = candidate_source(&system);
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
