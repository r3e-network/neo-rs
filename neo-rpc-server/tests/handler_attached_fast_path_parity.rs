//! Handler-attached fast-path parity.
//!
//! `ApplicationLogs` and `TokensTracker` are attached to every system here. The
//! `Auto` system is allowed to take the empty-block and simple-tx fast paths,
//! which synthesise their own receipts; the `Verify` system always runs the
//! canonical pipeline. Everything the two handlers persist, and every receipt
//! they are handed, must be identical.

use neo_execution::application_engine::TEST_MODE_GAS;
use neo_execution::ledger::ApplicationExecuted;
use neo_execution::ledger_contract::LedgerContract;
use neo_execution::native::{GasToken, NativeContract, NativeHelpers};
use neo_primitives::{CallFlags, UInt160, UInt256, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Block, Header, Signer, Transaction};
use neo_protocol::witness::Witness;
use neo_rpc_server::application_logs::{ApplicationLogsService, ApplicationLogsSettings};
use neo_rpc_server::tokens_tracker::{TokensTracker, TokensTrackerSettings};
use neo_storage::persistence::providers::MemoryStoreProvider;
use neo_storage::persistence::{PersistenceDataCache, SeekDirection, Store, StoreProvider};
use neo_system::events::handlers::{CommittedHandler, CommittingHandler};
use neo_system::{ExecutionMode, NeoSystem};
use neo_vm::{OpCode, ScriptBuilder};
use std::sync::{Arc, Mutex};

/// Records every receipt list a committing handler is handed, per block.
#[derive(Default)]
struct ReceiptProbe {
    seen: Mutex<Vec<(u32, Vec<ApplicationExecuted>)>>,
    /// The `LedgerContract` height visible in the committing snapshot handed to
    /// the handler, per block.
    ///
    /// Every handler here declares `requires_ledger_writes_visible_in_snapshot()
    /// == false`, so an eligible empty-block fast path stages the ledger entries
    /// commit-only and the handler must observe the *previous* height. The
    /// canonical pipeline always shows the block's own height.
    snapshot_height: Mutex<Vec<(u32, Option<u32>)>>,
}

impl CommittingHandler for ReceiptProbe {
    fn run_during_fast_sync(&self) -> bool {
        true
    }

    fn requires_ledger_writes_visible_in_snapshot(&self) -> bool {
        // Matches the two production handlers: no `LedgerContract` reads.
        false
    }

    fn blockchain_committing_handler(
        &self,
        _system: Option<&NeoSystem>,
        block: &Block,
        snapshot: &PersistenceDataCache,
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

fn make_block(
    index: u32,
    prev_hash: UInt256,
    timestamp: u64,
    transactions: Vec<Transaction>,
) -> Block {
    let mut header = Header::new();
    header.set_index(index);
    header.set_prev_hash(prev_hash);
    header.set_next_consensus(UInt160::zero());
    header.set_timestamp(timestamp);
    header.witness = Witness::new();
    let mut block = Block {
        header,
        transactions,
    };
    block.rebuild_merkle_root();
    block
}

/// The same `System.Contract.Call(GasToken, "transfer", ...)` shape the
/// simple-tx fast path recognises, followed by `ASSERT`.
fn gas_transfer_tx(nonce: u32, from: UInt160, to: UInt160, amount: i64) -> Transaction {
    let mut builder = ScriptBuilder::new();
    builder.emit_opcode(OpCode::PUSHNULL);
    builder.emit_push_int(amount);
    builder.emit_push(&to.to_bytes());
    builder.emit_push(&from.to_bytes());
    builder.emit_push_int(4);
    builder.emit_opcode(OpCode::PACK);
    builder.emit_push_int(CallFlags::ALL.bits() as i64);
    builder.emit_push(b"transfer");
    builder.emit_push(&GasToken::new().hash().to_bytes());
    builder
        .emit_syscall("System.Contract.Call")
        .expect("syscall");
    builder.emit_opcode(OpCode::ASSERT);

    let mut transaction = Transaction::new();
    transaction.set_nonce(nonce);
    transaction.set_system_fee(TEST_MODE_GAS);
    transaction.set_network_fee(0);
    transaction.set_valid_until_block(100);
    transaction.set_signers(vec![Signer::new(from, WitnessScope::CALLED_BY_ENTRY)]);
    transaction.set_witnesses(vec![Witness::new()]);
    transaction.set_script(builder.to_array());
    transaction
}

/// Heights 1 and 3 are empty blocks, heights 2 and 4 carry one GAS transfer.
fn build_chain(settings: &ProtocolSettings, genesis_hash: UInt256) -> Vec<Block> {
    let sender = NativeHelpers::get_bft_address(&settings.standby_validators());
    let recipient = UInt160::from_bytes(&[0x42u8; 20]).expect("recipient");

    let plan: [(bool, u32); 4] = [(false, 0), (true, 1), (false, 0), (true, 2)];
    let mut blocks = Vec::with_capacity(plan.len());
    let mut prev_hash = genesis_hash;
    for (offset, (has_tx, nonce)) in plan.into_iter().enumerate() {
        let index = offset as u32 + 1;
        let timestamp = u64::from(index) * 15_000;
        let transactions = if has_tx {
            vec![gas_transfer_tx(nonce, sender, recipient, 1_000_000)]
        } else {
            Vec::new()
        };
        let block = make_block(index, prev_hash, timestamp, transactions);
        prev_hash = block.hash();
        blocks.push(block);
    }
    blocks
}

fn build_empty_chain(genesis_hash: UInt256, count: u32) -> Vec<Block> {
    let mut blocks = Vec::with_capacity(count as usize);
    let mut prev_hash = genesis_hash;
    for offset in 0..count {
        let index = offset + 1;
        let timestamp = u64::from(index) * 15_000;
        let block = make_block(index, prev_hash, timestamp, Vec::new());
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

fn assert_persisted_parity(fast: &Harness, canonical: &Harness, require_tracker_records: bool) {
    let fast_logs = dump(fast.logs_store.as_ref());
    let canonical_logs = dump(canonical.logs_store.as_ref());
    assert!(
        !fast_logs.is_empty(),
        "ApplicationLogs must have persisted records"
    );
    assert_eq!(
        fast_logs, canonical_logs,
        "ApplicationLogs persisted records must match the canonical pipeline"
    );

    let fast_tracker = dump(fast.tracker_store.as_ref());
    let canonical_tracker = dump(canonical.tracker_store.as_ref());
    if require_tracker_records {
        assert!(
            !fast_tracker.is_empty(),
            "TokensTracker must have persisted records"
        );
    }
    assert_eq!(
        fast_tracker, canonical_tracker,
        "TokensTracker transfer/balance records must match the canonical pipeline"
    );
}

/// Proves the empty-block fast path really ran: with every handler declaring
/// `requires_ledger_writes_visible_in_snapshot() == false` the fast path stages
/// the ledger entries commit-only, so the handler must still see a *previous*
/// height while the canonical pipeline already shows the block's own height.
///
/// `expectations` lists `(block height, ledger height the fast handler must see)`.
/// A single-block fast path stages only its own block, so it shows `height - 1`;
/// an all-empty batch stages the whole range at once, so every block still sees
/// the pre-batch height.
fn assert_empty_blocks_staged_ledger_only(
    fast: &Harness,
    canonical: &Harness,
    expectations: &[(u32, u32)],
) {
    let fast_seen = fast
        .probe
        .snapshot_height
        .lock()
        .expect("probe lock")
        .clone();
    let canonical_seen = canonical
        .probe
        .snapshot_height
        .lock()
        .expect("probe lock")
        .clone();
    for (height, expected_fast_height) in expectations {
        let fast_entry = fast_seen
            .iter()
            .find(|(seen, _)| seen == height)
            .unwrap_or_else(|| panic!("fast handler must run at height {height}"));
        let canonical_entry = canonical_seen
            .iter()
            .find(|(seen, _)| seen == height)
            .unwrap_or_else(|| panic!("canonical handler must run at height {height}"));
        assert_eq!(
            fast_entry.1,
            Some(*expected_fast_height),
            "empty-block fast path must hand the handler a snapshot without its own ledger writes at height {height}"
        );
        assert_eq!(
            canonical_entry.1,
            Some(*height),
            "canonical pipeline must show the block's own ledger height at height {height}"
        );
    }
}

/// Proves the simple-tx fast path really ran: the block-level `SimpleTxFastState`
/// records direct-transfer attempts without an engine outcome, whereas the
/// canonical pipeline dispatches through the engine and records halts.
fn assert_simple_tx_fast_dispatch(fast: &Harness, canonical: &Harness, expected_blocks: u64) {
    let fast_stats = fast.system.execution_stats().fast_path_snapshot();
    let canonical_stats = canonical.system.execution_stats().fast_path_snapshot();
    assert_eq!(
        fast_stats.direct_attempts, expected_blocks,
        "every simple-tx block must be dispatched by the block-level fast state"
    );
    assert_eq!(
        fast_stats.direct_halts, 0,
        "an engine-level halt means the simple-tx block fell back to the canonical pipeline"
    );
    assert!(
        canonical_stats.direct_halts > 0,
        "the canonical baseline must dispatch simple-tx blocks through the engine"
    );
}

fn assert_probe_parity(fast: &Harness, canonical: &Harness) {
    let fast_seen = fast.probe.seen.lock().expect("probe lock").clone();
    let canonical_seen = canonical.probe.seen.lock().expect("probe lock").clone();
    assert_eq!(
        fast_seen.len(),
        canonical_seen.len(),
        "handlers must run exactly once per block"
    );
    assert!(!fast_seen.is_empty(), "handlers must have run");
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
}

#[tokio::test(flavor = "multi_thread")]
async fn handler_attached_single_block_fast_path_matches_canonical_persisted_data() {
    let settings = ProtocolSettings::testnet();
    let fast = build_harness(&settings, ExecutionMode::Auto);
    let canonical = build_harness(&settings, ExecutionMode::Verify);
    assert_eq!(
        fast.system.genesis_block().hash(),
        canonical.system.genesis_block().hash()
    );

    let blocks = build_chain(&settings, fast.system.genesis_block().hash());
    for block in &blocks {
        fast.system
            .persist_block_with_execution_mode(block.clone(), ExecutionMode::Auto)
            .expect("fast persist");
        canonical
            .system
            .persist_block_with_execution_mode(block.clone(), ExecutionMode::Verify)
            .expect("canonical persist");
    }

    assert_persisted_parity(&fast, &canonical, true);
    assert_probe_parity(&fast, &canonical);
    assert_empty_blocks_staged_ledger_only(&fast, &canonical, &[(1, 0), (3, 2)]);
    assert_simple_tx_fast_dispatch(&fast, &canonical, 2);

    fast.system.shutdown().await.expect("fast shutdown");
    canonical
        .system
        .shutdown()
        .await
        .expect("canonical shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn handler_attached_batch_fast_path_matches_canonical_persisted_data() {
    let settings = ProtocolSettings::testnet();
    let fast = build_harness(&settings, ExecutionMode::Auto);
    let canonical = build_harness(&settings, ExecutionMode::Verify);

    let blocks = build_chain(&settings, fast.system.genesis_block().hash());
    fast.system
        .persist_block_batch(blocks.clone())
        .expect("fast batch persist");
    for block in &blocks {
        canonical
            .system
            .persist_block_with_execution_mode(block.clone(), ExecutionMode::Verify)
            .expect("canonical persist");
    }

    // A mixed batch cannot stage ledger entries commit-only (`raw_ledger` needs
    // an all-empty batch), so the simple-tx dispatch counters are the branch
    // evidence here.
    assert_persisted_parity(&fast, &canonical, true);
    assert_probe_parity(&fast, &canonical);
    assert_simple_tx_fast_dispatch(&fast, &canonical, 2);

    fast.system.shutdown().await.expect("fast shutdown");
    canonical
        .system
        .shutdown()
        .await
        .expect("canonical shutdown");
}

/// An all-empty batch is the only shape that stages ledger entries commit-only,
/// so it is the case that proves the batch empty-block fast path ran with the
/// handlers attached instead of falling back to the canonical pipeline.
#[tokio::test(flavor = "multi_thread")]
async fn handler_attached_all_empty_batch_fast_path_matches_canonical_persisted_data() {
    let settings = ProtocolSettings::testnet();
    let fast = build_harness(&settings, ExecutionMode::Auto);
    let canonical = build_harness(&settings, ExecutionMode::Verify);

    let blocks = build_empty_chain(fast.system.genesis_block().hash(), 3);
    fast.system
        .persist_block_batch(blocks.clone())
        .expect("fast batch persist");
    for block in &blocks {
        canonical
            .system
            .persist_block_with_execution_mode(block.clone(), ExecutionMode::Verify)
            .expect("canonical persist");
    }

    assert_persisted_parity(&fast, &canonical, false);
    assert_probe_parity(&fast, &canonical);
    assert_empty_blocks_staged_ledger_only(&fast, &canonical, &[(1, 0), (2, 0), (3, 0)]);

    fast.system.shutdown().await.expect("fast shutdown");
    canonical
        .system
        .shutdown()
        .await
        .expect("canonical shutdown");
}
