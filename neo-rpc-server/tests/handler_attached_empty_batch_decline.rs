//! Point 3 — a handler-attached all-empty batch must never turn a safe
//! canonical fallback into a whole-batch hard error.
//!
//! With `ApplicationLogs` + `TokensTracker` attached, both handlers declare
//! `requires_ledger_writes_visible_in_snapshot() == false`, so an all-empty
//! batch becomes eligible for commit-only raw ledger staging
//! (`raw_ledger_for_empty_batch`). Commit-only staging is irreversible: once
//! the first block has staged its ledger entries commit-only, a later decline
//! can no longer fall back to the canonical pipeline, and `block_flow` raises
//! a hard error for the whole batch.
//!
//! The pre-flight check added in `EmptyBatchFastState::can_prepare_range_without_decline`
//! therefore has to prove, before the first block stages anything, that no
//! block in the range can decline. This test forces a decline that only the
//! `i128` fast path can observe (a committee GAS balance one reward below
//! `i128::MAX`) at a height *after* the first block, so the batch must keep
//! the wrapped (readable) ledger writes and fall back to the canonical
//! pipeline for that one block.

use neo_execution::ledger::ApplicationExecuted;
use neo_execution::ledger_contract::LedgerContract;
use neo_execution::{GasToken, NeoToken};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Block, Header};
use neo_protocol::witness::Witness;
use neo_rpc_server::application_logs::{ApplicationLogsService, ApplicationLogsSettings};
use neo_rpc_server::tokens_tracker::{TokensTracker, TokensTrackerSettings};
use neo_storage::persistence::providers::MemoryStoreProvider;
use neo_storage::persistence::{SeekDirection, Store, StoreCache, StoreProvider};
use neo_storage::{StorageItem, StorageKey};
use neo_system::events::handlers::{CommittedHandler, CommittingHandler};
use neo_system::{ExecutionMode, NeoSystem};
use std::sync::{Arc, Mutex};

/// Records every receipt list a committing handler is handed, plus the
/// `LedgerContract` height visible in the committing snapshot.
#[derive(Default)]
struct ReceiptProbe {
    seen: Mutex<Vec<(u32, Vec<ApplicationExecuted>)>>,
    snapshot_height: Mutex<Vec<(u32, Option<u32>)>>,
}

impl CommittingHandler for ReceiptProbe {
    fn run_during_fast_sync(&self) -> bool {
        true
    }

    fn requires_ledger_writes_visible_in_snapshot(&self) -> bool {
        false
    }

    fn blockchain_committing_handler(
        &self,
        _system: Option<&NeoSystem>,
        block: &Block,
        snapshot: &neo_storage::persistence::PersistenceDataCache,
        application_executed_list: &[ApplicationExecuted],
    ) {
        let visible = LedgerContract::new().current_index(snapshot).ok();
        self.snapshot_height
            .lock()
            .expect("probe lock")
            .push((block.index(), visible));
        self.seen
            .lock()
            .expect("probe lock")
            .push((block.index(), application_executed_list.to_vec()));
    }
}

struct Harness {
    system: Arc<NeoSystem>,
    logs_store: Arc<dyn Store>,
    tracker_store: Arc<dyn Store>,
    probe: Arc<ReceiptProbe>,
}

fn build_harness(settings: &ProtocolSettings, mode: ExecutionMode) -> Harness {
    let system = NeoSystem::new(settings.clone(), None, None).expect("system");
    system.set_execution_mode(mode);

    let provider = MemoryStoreProvider::new();
    let logs_store = provider.get_store("application-logs").expect("logs store");
    let tracker_store = provider.get_store("tokens-tracker").expect("tracker store");

    let logs = Arc::new(ApplicationLogsService::new(
        ApplicationLogsSettings {
            network: settings.network,
            ..ApplicationLogsSettings::default()
        },
        Arc::clone(&logs_store),
    ));
    let tracker = Arc::new(TokensTracker::new(
        TokensTrackerSettings {
            network: settings.network,
            enabled_trackers: vec!["NEP-17".to_string()],
            ..TokensTrackerSettings::default()
        },
        Arc::clone(&tracker_store),
        Arc::clone(&system),
    ));
    let probe = Arc::new(ReceiptProbe::default());

    let logs_committing: Arc<dyn CommittingHandler + Send + Sync> = logs.clone();
    let logs_committed: Arc<dyn CommittedHandler + Send + Sync> = logs.clone();
    let tracker_committing: Arc<dyn CommittingHandler + Send + Sync> = tracker.clone();
    let tracker_committed: Arc<dyn CommittedHandler + Send + Sync> = tracker.clone();
    let probe_committing: Arc<dyn CommittingHandler + Send + Sync> = probe.clone();

    system
        .register_committing_handler(logs_committing)
        .expect("register application logs committing");
    system
        .register_committed_handler(logs_committed)
        .expect("register application logs committed");
    system
        .register_committing_handler(tracker_committing)
        .expect("register tokens tracker committing");
    system
        .register_committed_handler(tracker_committed)
        .expect("register tokens tracker committed");
    system
        .register_committing_handler(probe_committing)
        .expect("register receipt probe");

    Harness {
        system,
        logs_store,
        tracker_store,
        probe,
    }
}

fn make_block(index: u32, prev_hash: UInt256, timestamp: u64) -> Block {
    let mut header = Header::new();
    header.set_index(index);
    header.set_prev_hash(prev_hash);
    header.set_next_consensus(UInt160::zero());
    header.set_timestamp(timestamp);
    header.witness = Witness::new();
    let mut block = Block {
        header,
        transactions: Vec::new(),
    };
    block.rebuild_merkle_root();
    block
}

fn build_empty_chain(genesis_hash: UInt256, count: u32) -> Vec<Block> {
    let mut blocks = Vec::with_capacity(count as usize);
    let mut prev_hash = genesis_hash;
    for offset in 0..count {
        let index = offset + 1;
        let timestamp = u64::from(index) * 15_000;
        let block = make_block(index, prev_hash, timestamp);
        prev_hash = block.hash();
        blocks.push(block);
    }
    blocks
}

fn dump(store: &dyn Store) -> Vec<(Vec<u8>, Vec<u8>)> {
    store
        .find(None, SeekDirection::Forward)
        .map(|(key, value)| (key.to_array(), value.value_bytes().into_owned()))
        .collect()
}

/// Writes `balance` into the GAS account row of `committee[index]` out of band,
/// so the store state the fast path reads is not the pristine genesis state.
/// Returns the corrupted committee script hash.
fn poison_committee_gas_balance(
    system: &NeoSystem,
    settings: &ProtocolSettings,
    index: usize,
    balance: i128,
) -> UInt160 {
    let mut sc = StoreCache::new_from_snapshot(system.store().snapshot());
    let committee = NeoToken::new()
        .committee_script_hashes_snapshot(&sc, settings)
        .expect("committee script hashes");
    assert_eq!(
        committee.len(),
        settings.committee_members_count(),
        "genesis committee must match the configured committee size"
    );
    let victim = committee[index];
    let raw_key = GasToken::raw_account_key(&victim);
    let (buf, len) = GasToken::encode_account_state_i128_fast(balance);
    sc.update(
        StorageKey::from_bytes(&raw_key),
        StorageItem::from_bytes(buf[..len].to_vec()),
    );
    sc.try_commit().expect("external store commit");
    victim
}

fn assert_receipts_equal(
    height: u32,
    fast: &[ApplicationExecuted],
    canonical: &[ApplicationExecuted],
) {
    assert_eq!(
        fast.len(),
        canonical.len(),
        "receipt count mismatch at height {height}"
    );
    for (f, c) in fast.iter().zip(canonical.iter()) {
        assert_eq!(f.transaction.is_some(), c.transaction.is_some(), "{height}");
        assert_eq!(f.trigger, c.trigger, "trigger mismatch at height {height}");
        assert_eq!(
            f.vm_state, c.vm_state,
            "vm_state mismatch at height {height}"
        );
        assert_eq!(
            f.exception, c.exception,
            "exception mismatch at height {height}"
        );
        assert_eq!(
            f.gas_consumed, c.gas_consumed,
            "gas_consumed mismatch at height {height}"
        );
        assert_eq!(f.stack, c.stack, "stack mismatch at height {height}");
        assert_eq!(
            f.notifications.len(),
            c.notifications.len(),
            "notification count mismatch at height {height}"
        );
        for (fn_, cn_) in f.notifications.iter().zip(c.notifications.iter()) {
            assert_eq!(
                fn_.script_container.is_some(),
                cn_.script_container.is_some(),
                "notification container mismatch at height {height}"
            );
            assert_eq!(fn_.script_hash, cn_.script_hash, "{height}");
            assert_eq!(fn_.event_name, cn_.event_name, "{height}");
            assert_eq!(fn_.state, cn_.state, "{height}");
        }
        assert_eq!(
            f.logs.len(),
            c.logs.len(),
            "log count mismatch at height {height}"
        );
        for (fl, cl) in f.logs.iter().zip(c.logs.iter()) {
            assert_eq!(
                fl.script_container.is_some(),
                cl.script_container.is_some(),
                "log container mismatch at height {height}"
            );
            assert_eq!(fl.script_hash, cl.script_hash, "{height}");
            assert_eq!(fl.message, cl.message, "{height}");
        }
    }
}

fn assert_persisted_parity(fast: &Harness, canonical: &Harness) {
    assert_eq!(
        dump(fast.logs_store.as_ref()),
        dump(canonical.logs_store.as_ref()),
        "ApplicationLogs persisted records must match the canonical pipeline"
    );
    assert_eq!(
        dump(fast.tracker_store.as_ref()),
        dump(canonical.tracker_store.as_ref()),
        "TokensTracker records must match the canonical pipeline"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn handler_attached_all_empty_batch_declines_safely_instead_of_hard_error() {
    let settings = ProtocolSettings::testnet();
    let fast = build_harness(&settings, ExecutionMode::Auto);
    let canonical = build_harness(&settings, ExecutionMode::Verify);

    // `reward_index = height % committee_count`, so height 2 rewards
    // `committee[2]`. Poisoning only that member leaves heights 1 and 3 fully
    // eligible while making height 2 decline inside the `i128` fast path — a
    // decline that lands *after* the first block has already been applied.
    let committee_len = settings.committee_members_count();
    assert!(
        committee_len >= 4,
        "need at least 4 committee members so heights 2 and 3 reward different members"
    );
    let victim = poison_committee_gas_balance(&fast.system, &settings, 2, i128::MAX - 1);
    let canonical_victim =
        poison_committee_gas_balance(&canonical.system, &settings, 2, i128::MAX - 1);
    assert_eq!(
        victim, canonical_victim,
        "both systems must share the victim"
    );

    let blocks = build_empty_chain(fast.system.genesis_block().hash(), 3);

    // The whole batch must succeed: the declined block falls back to the
    // canonical pipeline instead of aborting the batch.
    let persisted = fast
        .system
        .persist_block_batch(blocks.clone())
        .expect("handler-attached all-empty batch must fall back to canonical, not hard-error");
    assert_eq!(persisted, 3);
    assert_eq!(fast.system.current_block_index(), 3);

    for block in &blocks {
        canonical
            .system
            .persist_block_with_execution_mode(block.clone(), ExecutionMode::Verify)
            .expect("canonical persist");
    }

    assert_persisted_parity(&fast, &canonical);

    // The handler must still run exactly once per block, with canonical receipts.
    let fast_seen = fast.probe.seen.lock().expect("probe lock").clone();
    let canonical_seen = canonical.probe.seen.lock().expect("probe lock").clone();
    assert_eq!(
        fast_seen.iter().map(|(h, _)| *h).collect::<Vec<_>>(),
        vec![1, 2, 3],
        "handlers must run exactly once per block, in order"
    );
    assert_eq!(fast_seen.len(), canonical_seen.len());
    for ((fast_height, fast_receipts), (canonical_height, canonical_receipts)) in
        fast_seen.iter().zip(canonical_seen.iter())
    {
        assert_eq!(fast_height, canonical_height);
        assert!(
            !fast_receipts.is_empty(),
            "fast path must hand the handler non-empty receipts at height {fast_height}"
        );
        assert_receipts_equal(*fast_height, fast_receipts, canonical_receipts);
    }

    // The pre-flight proof disabled commit-only raw ledger staging for this
    // batch, so every fast handler snapshot shows its own ledger height just
    // like the canonical pipeline.
    let fast_heights = fast
        .probe
        .snapshot_height
        .lock()
        .expect("probe lock")
        .clone();
    assert_eq!(
        fast_heights,
        vec![(1, Some(1)), (2, Some(2)), (3, Some(3))],
        "the fast path must not stage commit-only raw ledger entries when a decline is possible"
    );

    fast.system.shutdown().await.expect("fast shutdown");
    canonical
        .system
        .shutdown()
        .await
        .expect("canonical shutdown");
}
