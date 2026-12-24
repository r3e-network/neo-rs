 //! Point 2 — state-root session + `needs_executed` combination.
//!
//! `sole_state_service_handlers` only returns `Some` when
//! `StateServiceCommitHandlers` is the **sole** active committing handler, so
//! attaching `ApplicationLogs` + `TokensTracker` on top of the state service
//! already makes `sole_state_handlers == None` and the batch fast path takes
//! the logical-snapshot branch instead of the state-root session. Both shapes
//! are covered here:
//!
//! * [`state_service_with_rpc_handlers_fast_path_matches_canonical_roots_proofs_and_persisted_data`]
//!   — state service + `ApplicationLogs` + `TokensTracker`: state root / MPT
//!   proof / handler-persisted parity between the `Auto` fast path and the
//!   `Verify` canonical pipeline.
//! * [`state_root_session_handoff_under_receipt_consumer_matches_canonical_roots`]
//!   — state service as the sole committing handler plus an
//!   `application_executed` event-bus subscriber. The subscriber is what forces
//!   `needs_executed == true` without adding a second committing handler, so
//!   this is the only configuration that actually reaches the session handoff
//!   in `block_flow` (the `needs_executed` arms that call
//!   `StateRootBatchSession::finish_for_handoff`).

use neo_execution::application_engine::TEST_MODE_GAS;
use neo_execution::ledger::ApplicationExecuted;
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
use neo_system::state_service::StateServiceSettings;
use neo_system::{ExecutionMode, NeoSystem};
use neo_vm::{OpCode, ScriptBuilder};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::TryRecvError;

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
    logs_store: Option<Arc<dyn Store>>,
    tracker_store: Option<Arc<dyn Store>>,
    probe: Option<Arc<ReceiptProbe>>,
}

fn state_service_settings(settings: &ProtocolSettings) -> StateServiceSettings {
    StateServiceSettings {
        full_state: true,
        path: String::new(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: neo_primitives::UnhandledExceptionPolicy::StopPlugin,
    }
}

fn build_harness(
    settings: &ProtocolSettings,
    mode: ExecutionMode,
    with_rpc_handlers: bool,
) -> Harness {
    let system = NeoSystem::new_with_state_service(
        settings.clone(),
        None,
        None,
        Some(state_service_settings(settings)),
    )
    .expect("state-service system");
    system.set_execution_mode(mode);

    if !with_rpc_handlers {
        return Harness {
            system,
            logs_store: None,
            tracker_store: None,
            probe: None,
        };
    }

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
        logs_store: Some(logs_store),
        tracker_store: Some(tracker_store),
        probe: Some(probe),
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
    let recipient = UInt160::from_bytes(&[0x55u8; 20]).expect("recipient");

    let plan: [(bool, u32); 4] = [(false, 0), (true, 1), (false, 0), (true, 2)];
    let mut blocks = Vec::with_capacity(plan.len());
    let mut prev_hash = genesis_hash;
    for (offset, (has_tx, nonce)) in plan.into_iter().enumerate() {
        let index = offset as u32 + 1;
        let timestamp = 1_700_000_000_000 + u64::from(index) * 15_000;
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

/// Heights 1 and 2 carry one GAS transfer, heights 3 and 4 are empty.
///
/// The first fast-path block in the batch is a simple-tx block, so this is the
/// shape that reaches the simple-tx `needs_executed` handoff arm (the
/// empty-block arm consumes the session first on an empty-first batch).
fn build_tx_first_chain(settings: &ProtocolSettings, genesis_hash: UInt256) -> Vec<Block> {
    let sender = NativeHelpers::get_bft_address(&settings.standby_validators());
    let recipient = UInt160::from_bytes(&[0x55u8; 20]).expect("recipient");

    let plan: [(bool, u32); 4] = [(true, 1), (true, 2), (false, 0), (false, 0)];
    let mut blocks = Vec::with_capacity(plan.len());
    let mut prev_hash = genesis_hash;
    for (offset, (has_tx, nonce)) in plan.into_iter().enumerate() {
        let index = offset as u32 + 1;
        let timestamp = 1_700_000_000_000 + u64::from(index) * 15_000;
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

fn drain_events(rx: &mut broadcast::Receiver<ApplicationExecuted>) -> Vec<ApplicationExecuted> {
    let mut out = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(event) => out.push(event),
            Err(TryRecvError::Empty) | Err(TryRecvError::Closed) => break,
            Err(TryRecvError::Lagged(missed)) => {
                panic!("event-bus subscriber lagged and missed {missed} executions")
            }
        }
    }
    out
}

/// Asserts state root / MPT proof parity for every height in `0..=max_height`
/// and that no root record is missing after the batch.
fn assert_state_root_and_proof_parity(fast: &NeoSystem, canonical: &NeoSystem, max_height: u32) {
    let fast_handlers = fast
        .state_commit_handlers()
        .expect("fast state commit handlers");
    let canonical_handlers = canonical
        .state_commit_handlers()
        .expect("canonical state commit handlers");
    let fast_store_cache = fast.store_cache();
    let canonical_store_cache = canonical.store_cache();
    let gas_hash = GasToken::new().hash();
    let supply_key = GasToken::raw_total_supply_key();

    for height in 0..=max_height {
        let fast_root = fast_handlers
            .get_state_root(height)
            .unwrap_or_else(|| panic!("fast path lost the state root at height {height}"));
        let canonical_root = canonical_handlers
            .get_state_root(height)
            .unwrap_or_else(|| panic!("canonical path lost the state root at height {height}"));
        assert_eq!(
            fast_root.root_hash, canonical_root.root_hash,
            "StateRoot hash mismatch at height {height}"
        );

        let fast_proof = neo_system::state_service::proofs::get_proof(
            &fast_store_cache,
            fast_root.root_hash,
            &gas_hash,
            &supply_key[4..],
        )
        .expect("fast proof");
        let canonical_proof = neo_system::state_service::proofs::get_proof(
            &canonical_store_cache,
            canonical_root.root_hash,
            &gas_hash,
            &supply_key[4..],
        )
        .expect("canonical proof");
        let fast_value =
            neo_system::state_service::proofs::verify_proof(fast_root.root_hash, &fast_proof)
                .expect("fast verify proof");
        let canonical_value = neo_system::state_service::proofs::verify_proof(
            canonical_root.root_hash,
            &canonical_proof,
        )
        .expect("canonical verify proof");
        assert_eq!(
            fast_value, canonical_value,
            "MPT proven value mismatch at height {height}"
        );

        let mut fast_decoded = neo_mpt::StateProof::decode(&fast_proof).expect("decode fast proof");
        let mut canonical_decoded =
            neo_mpt::StateProof::decode(&canonical_proof).expect("decode canonical proof");
        fast_decoded.nodes.sort();
        canonical_decoded.nodes.sort();
        assert_eq!(
            fast_decoded, canonical_decoded,
            "MPT inclusion proof node set mismatch at height {height}"
        );
    }

    let fast_state_store = fast
        .context()
        .state_store_typed()
        .expect("fast state store handle")
        .expect("fast state store");
    let canonical_state_store = canonical
        .context()
        .state_store_typed()
        .expect("canonical state store handle")
        .expect("canonical state store");
    assert_eq!(
        fast_state_store.local_root_index_opt(),
        Some(max_height),
        "the fast path must not lose the local state-root cursor"
    );
    assert_eq!(
        canonical_state_store.local_root_index_opt(),
        Some(max_height)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn state_service_with_rpc_handlers_fast_path_matches_canonical_roots_proofs_and_persisted_data()
 {
    let settings = ProtocolSettings::testnet();
    let fast = build_harness(&settings, ExecutionMode::Auto, true);
    let canonical = build_harness(&settings, ExecutionMode::Verify, true);

    let blocks = build_chain(&settings, fast.system.genesis_block().hash());
    let max_height = blocks.last().expect("blocks").index();

    fast.system
        .persist_block_batch(blocks.clone())
        .expect("fast batch persist");
    for block in &blocks {
        canonical
            .system
            .persist_block_with_execution_mode(block.clone(), ExecutionMode::Verify)
            .expect("canonical persist");
    }

    assert_state_root_and_proof_parity(&fast.system, &canonical.system, max_height);

    assert_eq!(
        dump(fast.logs_store.as_ref().expect("logs store").as_ref()),
        dump(canonical.logs_store.as_ref().expect("logs store").as_ref()),
        "ApplicationLogs persisted records must match the canonical pipeline"
    );
    assert_eq!(
        dump(fast
            .tracker_store
            .as_ref()
            .expect("tracker store")
            .as_ref()),
        dump(canonical
            .tracker_store
            .as_ref()
            .expect("tracker store")
            .as_ref()),
        "TokensTracker records must match the canonical pipeline"
    );

    let fast_seen = fast
        .probe
        .as_ref()
        .expect("probe")
        .seen
        .lock()
        .expect("probe lock")
        .clone();
    let canonical_seen = canonical
        .probe
        .as_ref()
        .expect("probe")
        .seen
        .lock()
        .expect("probe lock")
        .clone();
    assert_eq!(
        fast_seen.iter().map(|(h, _)| *h).collect::<Vec<_>>(),
        vec![1, 2, 3, 4],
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
        assert_eq!(
            fast_receipts.len(),
            canonical_receipts.len(),
            "receipt count mismatch at height {fast_height}"
        );
    }

    // No intermediate or divergent state may survive the batch.
    assert_eq!(
        dump(fast.system.store().as_ref()),
        dump(canonical.system.store().as_ref()),
        "full store contents must match byte-for-byte"
    );

    fast.system.shutdown().await.expect("fast shutdown");
    canonical
        .system
        .shutdown()
        .await
        .expect("canonical shutdown");
}

/// The only configuration that reaches the `needs_executed` session handoff:
/// `StateServiceCommitHandlers` is the sole active committing handler (so
/// `sole_state_handlers` is `Some`) while an `application_executed` subscriber
/// forces `needs_executed == true`.
#[tokio::test(flavor = "multi_thread")]
async fn state_root_session_handoff_under_receipt_consumer_matches_canonical_roots() {
    let settings = ProtocolSettings::testnet();
    let fast = build_harness(&settings, ExecutionMode::Auto, false);
    let canonical = build_harness(&settings, ExecutionMode::Verify, false);

    let mut fast_rx = fast.system.event_bus().subscribe_application_executed();
    let mut canonical_rx = canonical
        .system
        .event_bus()
        .subscribe_application_executed();

    let blocks = build_chain(&settings, fast.system.genesis_block().hash());
    let max_height = blocks.last().expect("blocks").index();

    fast.system
        .persist_block_batch(blocks.clone())
        .expect("fast batch persist");
    for block in &blocks {
        canonical
            .system
            .persist_block_with_execution_mode(block.clone(), ExecutionMode::Verify)
            .expect("canonical persist");
    }

    // The subscriber is the only thing forcing `needs_executed`; if it received
    // nothing the handoff arms were never taken.
    let fast_events = drain_events(&mut fast_rx);
    let canonical_events = drain_events(&mut canonical_rx);
    assert!(
        !fast_events.is_empty(),
        "the event-bus subscriber must observe executions, otherwise needs_executed was false"
    );
    assert_eq!(
        fast_events.len(),
        canonical_events.len(),
        "handoff must not drop or duplicate executions"
    );
    for (index, (f, c)) in fast_events
        .iter()
        .zip(canonical_events.iter())
        .enumerate()
    {
        assert_eq!(f.trigger, c.trigger, "trigger mismatch at index {index}");
        assert_eq!(
            f.vm_state, c.vm_state,
            "vm_state mismatch at index {index}"
        );
        assert_eq!(
            f.notifications.len(),
            c.notifications.len(),
            "notification count mismatch at index {index}"
        );
    }

    assert_state_root_and_proof_parity(&fast.system, &canonical.system, max_height);

    assert_eq!(
        dump(fast.system.store().as_ref()),
        dump(canonical.system.store().as_ref()),
        "session handoff must not leave intermediate or divergent state behind"
    );

    fast.system.shutdown().await.expect("fast shutdown");
    canonical
        .system
        .shutdown()
        .await
        .expect("canonical shutdown");
}

/// Tx-first variant: the very first fast-path block in the batch is a
/// simple-tx block, so the open state-root session is handed off from the
/// simple-tx `needs_executed` arm instead of the empty-block arm.
#[tokio::test(flavor = "multi_thread")]
async fn state_root_session_handoff_on_tx_first_batch_matches_canonical_roots() {
    let settings = ProtocolSettings::testnet();
    let fast = build_harness(&settings, ExecutionMode::Auto, false);
    let canonical = build_harness(&settings, ExecutionMode::Verify, false);

    let mut fast_rx = fast.system.event_bus().subscribe_application_executed();
    let mut canonical_rx = canonical
        .system
        .event_bus()
        .subscribe_application_executed();

    let blocks = build_tx_first_chain(&settings, fast.system.genesis_block().hash());
    let max_height = blocks.last().expect("blocks").index();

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
    assert!(
        !fast_events.is_empty(),
        "the event-bus subscriber must observe executions, otherwise needs_executed was false"
    );
    assert_eq!(
        fast_events.len(),
        canonical_events.len(),
        "handoff must not drop or duplicate executions"
    );

    assert_state_root_and_proof_parity(&fast.system, &canonical.system, max_height);

    assert_eq!(
        dump(fast.system.store().as_ref()),
        dump(canonical.system.store().as_ref()),
        "session handoff must not leave intermediate or divergent state behind"
    );

    fast.system.shutdown().await.expect("fast shutdown");
    canonical
        .system
        .shutdown()
        .await
        .expect("canonical shutdown");
}
