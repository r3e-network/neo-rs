//! Point 1 — event-bus subscriber parity for the handler-attached fast paths.
//!
//! The other handler-attached tests never subscribe to the event bus, so
//! `ExecutionRecorder::has_event_subscribers()` is always `false` and the
//! `needs_executed` routing is only ever exercised through
//! `needs_execution_receipts()`. This test attaches a real
//! `application_executed` subscriber on top of `ApplicationLogs` +
//! `TokensTracker` and asserts that the `Auto` (fast path) system and the
//! `Verify` (canonical) system notify subscribers with the exact same
//! executions: same count, same order, same key fields, exactly once each,
//! and consistent with what the committing handlers were handed.
//!
//! The single-block fast paths deliberately decline when an
//! `application_executed` subscriber is attached, so the batch entry point is
//! the one that has to stay correct here.

use neo_execution::application_engine::TEST_MODE_GAS;
use neo_execution::ledger::ApplicationExecuted;
use neo_execution::native::{GasToken, NativeContract, NativeHelpers};
use neo_primitives::{CallFlags, TriggerType, UInt160, UInt256, WitnessScope};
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
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::TryRecvError;

/// Records every receipt list a committing handler is handed, per block.
#[derive(Default)]
struct ReceiptProbe {
    seen: Mutex<Vec<(u32, Vec<ApplicationExecuted>)>>,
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
        _snapshot: &PersistenceDataCache,
        application_executed_list: &[ApplicationExecuted],
    ) {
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

fn dump(store: &dyn Store) -> Vec<(Vec<u8>, Vec<u8>)> {
    store
        .find(None, SeekDirection::Forward)
        .map(|(key, value)| (key.to_array(), value.value_bytes().into_owned()))
        .collect()
}

/// Drains a broadcast receiver, failing loudly on a lagged subscriber so a
/// silently dropped event can never pass as "no event".
fn drain_events(rx: &mut broadcast::Receiver<ApplicationExecuted>) -> Vec<ApplicationExecuted> {
    let mut out = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(event) => out.push(event),
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            Err(TryRecvError::Lagged(missed)) => {
                panic!("event-bus subscriber lagged and missed {missed} executions")
            }
        }
    }
    out
}

fn assert_execution_equal(
    label: &str,
    index: usize,
    fast: &ApplicationExecuted,
    canonical: &ApplicationExecuted,
) {
    assert_eq!(
        fast.transaction.is_some(),
        canonical.transaction.is_some(),
        "{label}[{index}] transaction presence"
    );
    assert_eq!(
        fast.trigger, canonical.trigger,
        "{label}[{index}] trigger mismatch"
    );
    assert_eq!(
        fast.vm_state, canonical.vm_state,
        "{label}[{index}] vm_state mismatch"
    );
    assert_eq!(
        fast.exception, canonical.exception,
        "{label}[{index}] exception mismatch"
    );
    assert_eq!(
        fast.gas_consumed, canonical.gas_consumed,
        "{label}[{index}] gas_consumed mismatch"
    );
    assert_eq!(
        fast.stack, canonical.stack,
        "{label}[{index}] stack mismatch"
    );
    assert_eq!(
        fast.notifications.len(),
        canonical.notifications.len(),
        "{label}[{index}] notification count mismatch"
    );
    for (n, (fn_, cn_)) in fast
        .notifications
        .iter()
        .zip(canonical.notifications.iter())
        .enumerate()
    {
        assert_eq!(
            fn_.script_container.is_some(),
            cn_.script_container.is_some(),
            "{label}[{index}] notification {n} container mismatch"
        );
        assert_eq!(
            fn_.script_hash, cn_.script_hash,
            "{label}[{index}] notification {n} script_hash mismatch"
        );
        assert_eq!(
            fn_.event_name, cn_.event_name,
            "{label}[{index}] notification {n} event_name mismatch"
        );
        assert_eq!(
            fn_.state, cn_.state,
            "{label}[{index}] notification {n} state mismatch"
        );
    }
    assert_eq!(
        fast.logs.len(),
        canonical.logs.len(),
        "{label}[{index}] log count mismatch"
    );
    for (n, (fl, cl)) in fast.logs.iter().zip(canonical.logs.iter()).enumerate() {
        assert_eq!(
            fl.script_container.is_some(),
            cl.script_container.is_some(),
            "{label}[{index}] log {n} container mismatch"
        );
        assert_eq!(
            fl.script_hash, cl.script_hash,
            "{label}[{index}] log {n} script_hash mismatch"
        );
        assert_eq!(
            fl.message, cl.message,
            "{label}[{index}] log {n} message mismatch"
        );
    }
}

/// Splits a flat event stream into per-block slices using the per-block
/// receipt counts the committing handler observed.
fn slice_by_block<'a>(
    events: &'a [ApplicationExecuted],
    per_block: &[(u32, Vec<ApplicationExecuted>)],
    label: &str,
) -> Vec<(u32, &'a [ApplicationExecuted])> {
    let mut out = Vec::with_capacity(per_block.len());
    let mut offset = 0usize;
    for (height, receipts) in per_block {
        let end = offset + receipts.len();
        assert!(
            end <= events.len(),
            "{label}: event stream is shorter than the handler's per-block receipts at height {height}"
        );
        out.push((*height, &events[offset..end]));
        offset = end;
    }
    assert_eq!(
        offset,
        events.len(),
        "{label}: event stream has executions the handlers never saw"
    );
    out
}

fn assert_trigger_shape(label: &str, height: u32, slice: &[ApplicationExecuted], tx_count: usize) {
    let on_persist = slice
        .iter()
        .filter(|e| e.trigger == TriggerType::OnPersist)
        .count();
    let post_persist = slice
        .iter()
        .filter(|e| e.trigger == TriggerType::PostPersist)
        .count();
    let others = slice.len() - on_persist - post_persist;
    assert_eq!(
        on_persist, 1,
        "{label}: height {height} must notify OnPersist exactly once"
    );
    assert_eq!(
        post_persist, 1,
        "{label}: height {height} must notify PostPersist exactly once"
    );
    assert_eq!(
        others, tx_count,
        "{label}: height {height} must notify exactly {tx_count} transaction execution(s)"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn event_bus_subscriber_sees_identical_exactly_once_executions_on_fast_and_canonical() {
    let settings = ProtocolSettings::testnet();
    let fast = build_harness(&settings, ExecutionMode::Auto);
    let canonical = build_harness(&settings, ExecutionMode::Verify);

    // Subscribing before persisting is what flips `has_event_subscribers()`.
    let mut fast_rx = fast.system.event_bus().subscribe_application_executed();
    let mut canonical_rx = canonical
        .system
        .event_bus()
        .subscribe_application_executed();

    let blocks = build_chain(&settings, fast.system.genesis_block().hash());
    let tx_counts: Vec<(u32, usize)> = blocks
        .iter()
        .map(|block| (block.index(), block.transactions.len()))
        .collect();

    fast.system
        .persist_block_batch(blocks.clone())
        .expect("fast batch persist");
    for block in &blocks {
        canonical
            .system
            .persist_block_with_execution_mode(block.clone(), ExecutionMode::Verify)
            .expect("canonical persist");
    }

    let fast_events = drain_events(&mut fast_rx);
    let canonical_events = drain_events(&mut canonical_rx);

    assert!(!fast_events.is_empty(), "fast path must publish executions");
    assert_eq!(
        fast_events.len(),
        canonical_events.len(),
        "event-bus subscriber must see the same number of executions on both paths"
    );
    for (index, (f, c)) in fast_events.iter().zip(canonical_events.iter()).enumerate() {
        assert_execution_equal("event", index, f, c);
    }

    let fast_probe = fast.probe.seen.lock().expect("probe lock").clone();
    let canonical_probe = canonical.probe.seen.lock().expect("probe lock").clone();
    assert_eq!(
        fast_probe.iter().map(|(h, _)| *h).collect::<Vec<_>>(),
        tx_counts.iter().map(|(h, _)| *h).collect::<Vec<_>>(),
        "handlers must run exactly once per block, in order"
    );
    assert_eq!(
        fast_probe.iter().map(|(h, _)| *h).collect::<Vec<_>>(),
        canonical_probe.iter().map(|(h, _)| *h).collect::<Vec<_>>()
    );

    // The event stream must be exactly what the handlers were handed: no
    // execution may be published without reaching a handler, and none may be
    // published twice.
    let fast_slices = slice_by_block(&fast_events, &fast_probe, "fast");
    let canonical_slices = slice_by_block(&canonical_events, &canonical_probe, "canonical");
    assert_eq!(fast_slices.len(), canonical_slices.len());

    for ((height, fast_slice), (_, canonical_slice)) in
        fast_slices.iter().zip(canonical_slices.iter())
    {
        let tx_count = tx_counts
            .iter()
            .find(|(h, _)| h == height)
            .map(|(_, count)| *count)
            .expect("block height must be in the plan");
        assert_trigger_shape("fast", *height, fast_slice, tx_count);
        assert_trigger_shape("canonical", *height, canonical_slice, tx_count);

        assert_eq!(
            fast_slice.len(),
            canonical_slice.len(),
            "per-block event count mismatch at height {height}"
        );
        for (index, (f, c)) in fast_slice.iter().zip(canonical_slice.iter()).enumerate() {
            assert_execution_equal("per-block event", index, f, c);
        }

        // Events must not conflict with what the handlers persisted/observed.
        let probe_receipts = &fast_probe
            .iter()
            .find(|(h, _)| h == height)
            .expect("probe entry")
            .1;
        assert_eq!(
            probe_receipts.len(),
            fast_slice.len(),
            "handler receipt count must match the published event count at height {height}"
        );
        for (index, (p, e)) in probe_receipts.iter().zip(fast_slice.iter()).enumerate() {
            assert_execution_equal("probe vs event", index, p, e);
        }
    }

    // The events the handlers consumed must have produced identical persisted data.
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

    // The batch fast paths must really have run: an event-bus subscriber must
    // not have pushed every block onto the canonical pipeline.
    let fast_stats = fast.system.execution_stats().fast_path_snapshot();
    assert_eq!(
        fast_stats.direct_attempts, 2,
        "both simple-tx blocks must be dispatched by the block-level fast state"
    );
    assert_eq!(
        fast_stats.direct_halts, 0,
        "an engine-level halt means the simple-tx block fell back to the canonical pipeline"
    );

    fast.system.shutdown().await.expect("fast shutdown");
    canonical
        .system
        .shutdown()
        .await
        .expect("canonical shutdown");
}
