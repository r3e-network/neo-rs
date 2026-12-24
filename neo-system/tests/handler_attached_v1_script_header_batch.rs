//! Regression — a handler-attached all-empty batch that contains a version-1
//! header with a non-empty verification script must never arm commit-only raw
//! ledger staging.
//!
//! `EmptyBatchFastState::can_handle_block` declines such a header (the canonical
//! pipeline persists the `last_header_with_script` pointer for it), but
//! `can_handle_height_range` / `can_prepare_range_without_decline` only look at
//! heights. Without the up-front header scan, block 1 would stage its ledger
//! entries commit-only and the mid-batch decline at the version-1 block could no
//! longer fall back to the canonical pipeline safely.
//!
//! The probe records the `LedgerContract` height visible in every committing
//! snapshot: commit-only raw staging makes a block's own ledger entries
//! invisible to its handler, so `[(1, Some(1)), (2, Some(2)), (3, Some(3))]`
//! proves the batch never staged anything commit-only.

use neo_execution::ledger::ApplicationExecuted;
use neo_execution::ledger_contract::LedgerContract;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Block, Header};
use neo_protocol::witness::Witness;
use neo_storage::persistence::{PersistenceDataCache, SeekDirection, Store};
use neo_system::events::handlers::CommittingHandler;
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
    probe: Arc<ReceiptProbe>,
}

fn build_harness(settings: &ProtocolSettings, mode: ExecutionMode) -> Harness {
    let system = NeoSystem::new(settings.clone(), None, None).expect("system");
    system.set_execution_mode(mode);
    let probe = Arc::new(ReceiptProbe::default());
    let probe_committing: Arc<dyn CommittingHandler + Send + Sync> = probe.clone();
    system
        .register_committing_handler(probe_committing)
        .expect("register receipt probe");
    Harness { system, probe }
}

fn make_block(index: u32, prev_hash: UInt256, timestamp: u64, v1_with_script: bool) -> Block {
    let mut header = Header::new();
    header.set_index(index);
    header.set_prev_hash(prev_hash);
    header.set_next_consensus(UInt160::zero());
    header.set_timestamp(timestamp);
    header.witness = Witness::new();
    if v1_with_script {
        header.set_version(1);
        header.witness.set_verification_script(vec![0x51]);
    }
    let mut block = Block {
        header,
        transactions: Vec::new(),
    };
    block.rebuild_merkle_root();
    block
}

/// Three contiguous empty blocks; the middle one carries a version-1 header
/// with a non-empty verification script.
fn build_chain(genesis_hash: UInt256) -> Vec<Block> {
    let mut blocks = Vec::with_capacity(3);
    let mut prev_hash = genesis_hash;
    for index in 1..=3u32 {
        let block = make_block(index, prev_hash, u64::from(index) * 15_000, index == 2);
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
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn handler_attached_batch_with_v1_script_header_never_stages_then_falls_back() {
    let settings = ProtocolSettings::testnet();
    let fast = build_harness(&settings, ExecutionMode::Auto);
    let canonical = build_harness(&settings, ExecutionMode::Verify);

    let blocks = build_chain(fast.system.genesis_block().hash());
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[1].header.version(), 1);
    assert!(
        !blocks[1].header.witness.verification_script().is_empty(),
        "the middle block must carry a non-empty verification script"
    );

    // The whole batch must succeed: the version-1 block falls back to the
    // canonical pipeline instead of aborting the batch after staging.
    let persisted = fast
        .system
        .persist_block_batch(blocks.clone())
        .expect("handler-attached batch with a v1 script header must not hard-error");
    assert_eq!(persisted, 3);
    assert_eq!(fast.system.current_block_index(), 3);

    for block in &blocks {
        canonical
            .system
            .persist_block_with_execution_mode(block.clone(), ExecutionMode::Verify)
            .expect("canonical persist");
    }

    // The safe fallback must land exactly the canonical state.
    assert_eq!(
        dump(fast.system.store().as_ref()),
        dump(canonical.system.store().as_ref()),
        "the fast batch must land exactly the canonical persisted state"
    );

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

    // No commit-only raw ledger entry was ever staged for this batch, so every
    // handler snapshot shows its own ledger height just like the canonical
    // pipeline. Staging before the version-1 decline would show the previous
    // height instead.
    let fast_heights = fast
        .probe
        .snapshot_height
        .lock()
        .expect("probe lock")
        .clone();
    assert_eq!(
        fast_heights,
        vec![(1, Some(1)), (2, Some(2)), (3, Some(3))],
        "the fast path must not stage commit-only raw ledger entries for a batch \
         containing a version-1 header with a verification script"
    );

    fast.system.shutdown().await.expect("fast shutdown");
    canonical
        .system
        .shutdown()
        .await
        .expect("canonical shutdown");
}
