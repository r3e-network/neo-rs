#![allow(dead_code, unused_imports)]

use super::super::checkpoint::*;
use super::super::env::*;
use super::super::logs::*;
use super::super::run::*;
use super::super::session::*;
use super::super::*;
use super::*;
use crate::sync::import_batching::ImportDrainPolicy;
use crate::sync::import_telemetry::{
    FastPathDeltas, ImportCounters, ParallelDeltas, PersistenceProfileDeltas,
};
use neo_execution::Contract;
use neo_primitives::UInt160;
use neo_primitives::UInt256;
use neo_primitives::codec::Serializable;
use neo_primitives::constants::GENESIS_TIMESTAMP_MS;
use neo_protocol::payloads::Header;
use neo_protocol::payloads::block::Block;
use neo_protocol::witness::Witness;
use neo_rpc_server::application_logs::{ApplicationLogsService, PersistenceUnitOutcome};
use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStoreProvider};
use neo_storage::persistence::read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric};
use neo_storage::persistence::store::OnNewSnapshotDelegate;
use neo_storage::persistence::write_store::WriteStore;
use neo_storage::persistence::{
    SeekDirection, Store, StoreProvider, StoreSnapshot, storage::StorageConfig,
};
use neo_storage::{StorageError, StorageItem, StorageKey, StorageResult};
use neo_system::events::handlers::{CommittedHandler, CommittingHandler};
use neo_vm::OpCode;
use neo_wallets::KeyPair;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[tokio::test(flavor = "multi_thread")]
async fn resume_after_a_batched_import_skips_every_persisted_height() {
    let root = tempfile::tempdir().expect("temporary directory");
    let acc = root.path().join("chain.0.acc");

    let first = TestNode::open(root.path());
    write_empty_archive(&acc, &first, 6);
    let first_summary = first
        .import(&acc, None, test_policy(3, 10_000))
        .expect("batched import");
    let first_storage = first.chain_dump();
    let first_logs = first.logs_dump();
    let validator = first.validator.clone();
    first.close().await;

    // Reopening the same paths is what a restart does: the importer must see
    // the batched tip and skip exactly the heights it already persisted.
    let second = TestNode::open_with_logs_store(root.path(), validator, |store| store);
    assert_eq!(second.system.current_block_index(), 6);
    let second_summary = second
        .import(&acc, None, test_policy(3, 10_000))
        .expect("resumed import");
    let second_storage = second.chain_dump();
    let second_logs = second.logs_dump();
    second.close().await;

    assert_eq!(first_summary.imported, 6);
    assert_eq!(first_summary.counters.empty_block_batches, 2);
    assert_eq!(second_summary.imported, 0);
    assert_eq!(second_summary.skipped, 6);
    assert_eq!(second_summary.final_height, 6);
    assert_eq!(second_summary.counters.empty_block_batches, 0);
    assert_eq!(
        first_storage, second_storage,
        "a resumed import must not rewrite the persisted chain"
    );
    assert_eq!(
        first_logs, second_logs,
        "a resumed import must not add application logs"
    );
}

#[tokio::test]
async fn logs_unit_is_a_no_op_without_a_registered_logs_service() {
    let system = memory_system();
    let unit = LogsUnit::begin(&system).expect("open a unit without a logs service");
    unit.finish().expect("finish a unit without a logs service");
    LogsUnit::begin(&system)
        .expect("open a unit without a logs service")
        .abort();
}

#[tokio::test]
async fn logs_watermark_verification_rejects_records_without_a_watermark() {
    let system = memory_system();
    let logs = attach_logs_service(&system).logs;

    let error = verify_logs_watermark(&logs, 1, &hash_of(0x01), 3, "unit-test")
        .expect_err("committed records without a watermark must not verify");
    assert!(
        error
            .to_string()
            .contains("without a durable block watermark"),
        "unexpected error: {error}"
    );

    // Nothing committed is not a failure: a plugin that stopped on its
    // exception policy leaves exactly this state and must not fail an import.
    verify_logs_watermark(&logs, 1, &hash_of(0x01), 0, "unit-test")
        .expect("an empty flush needs no watermark");
}

#[tokio::test]
async fn logs_watermark_verification_rejects_a_watermark_ahead_of_the_chain() {
    let system = memory_system();
    let logs = attach_logs_service(&system).logs;
    let session = LogsSession::begin(&system, 0, &UInt256::default()).expect("open session");

    let mut block = empty_block(9, hash_of(0x09));
    let block_hash = block.hash();
    assert_eq!(
        logs.begin_persistence_unit(),
        PersistenceUnitOutcome::Started
    );
    stage_block(&logs, &system, &block);
    logs.finish_persistence_unit().expect("finish unit");
    logs.flush_accepted().expect("flush accepted");
    assert_eq!(
        logs.watermark(),
        None,
        "a commit alone must not certify durability"
    );
    logs.try_flush_durable().expect("durable logs flush");
    assert_eq!(logs.watermark(), Some((9, block_hash)));

    let error = verify_logs_watermark(&logs, 8, &hash_of(0x08), 0, "unit-test")
        .expect_err("logs ahead of the chain must not verify");
    assert!(
        error
            .to_string()
            .contains("is ahead of the checkpoint height"),
        "unexpected error: {error}"
    );

    // The same watermark matches the checkpoint it actually describes.
    verify_logs_watermark(&logs, 9, &block_hash, 1, "unit-test")
        .expect("the flushed watermark must match its own checkpoint");
    session.end().expect("end session");
}

/// The checkpoint flushes the chain first, so a chain flush that cannot
/// become durable must leave the logs exactly where they were.
#[tokio::test]
async fn a_failed_chain_flush_leaves_the_logs_watermark_unmoved() {
    let system = memory_system();
    let attached = attach_logs_service(&system);
    let logs = &attached.logs;
    let session = LogsSession::begin(&system, 0, &UInt256::default()).expect("open session");
    assert!(logs.import_session_active());

    let mut block = empty_block(1, hash_of(0x01));
    assert_eq!(
        logs.begin_persistence_unit(),
        PersistenceUnitOutcome::Started
    );
    stage_block(logs, &system, &block);
    logs.finish_persistence_unit().expect("finish unit");
    assert_eq!(logs.flush_telemetry().pending_records, 1);

    let checkpoint = read_local_checkpoint(&system);
    let error = flush_and_verify_checkpoint(
        &system,
        None,
        checkpoint.height,
        &checkpoint.hash,
        1,
        0,
        "ordering-test",
    )
    .expect_err("a memory store cannot report a durable chain flush");
    assert!(
        error
            .to_string()
            .contains("durable chain-store flush failed"),
        "unexpected error: {error}"
    );

    // Step two of the checkpoint is the first that can fail it, so the logs
    // never advanced: the record is still pending and nothing was written.
    assert_eq!(logs.watermark(), None);
    assert_eq!(logs.flush_telemetry().pending_records, 1);
    assert!(
        attached.store.stored_records() == 0,
        "a failed chain flush must not commit application logs"
    );

    // Closing the session still writes the record, so nothing was lost, but a
    // closing commit is not a durable flush: the watermark stays where the
    // last confirmed flush left it.
    let deltas = session.end().expect("end session");
    assert_eq!(deltas.flush_count, 1);
    assert_eq!(deltas.pending_records, 0);
    assert!(
        attached.store.stored_records() > 0,
        "the closing commit must write the record it inherited"
    );
    assert_eq!(
        logs.watermark(),
        None,
        "a closing commit without a durable flush must not certify a block"
    );
}

/// A logs durable flush that fails must fail the checkpoint instead of
/// certifying it.
///
/// The chain store is a real RocksDB, so its own fallible flush succeeds and
/// the checkpoint really does reach the logs step. That is what makes the
/// failure evidence about the logs gate rather than about the chain.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_logs_durable_flush_fails_the_checkpoint() {
    let root = tempfile::tempdir().expect("temporary directory");
    let store_slot: Arc<Mutex<Option<Arc<ObservedLogsStore>>>> = Arc::new(Mutex::new(None));
    let node = {
        let slot = Arc::clone(&store_slot);
        TestNode::open_with_logs_store(
            root.path(),
            KeyPair::generate().expect("validator keypair"),
            move |inner| {
                let store = Arc::new(ObservedLogsStore::new(
                    inner,
                    Arc::new(Mutex::new(Vec::new())),
                ));
                *slot.lock().expect("store slot") = Some(Arc::clone(&store));
                store as Arc<dyn Store>
            },
        )
    };
    let observed = store_slot
        .lock()
        .expect("store slot")
        .clone()
        .expect("observed logs store");
    observed.watch(&node.logs);
    // `open` flushed the genesis records itself; every later flush fails.
    observed.observations.lock().expect("observations").clear();
    observed.arm();

    let acc = root.path().join("chain.0.acc");
    write_empty_archive(&acc, &node, 2);
    let error = node
        .import(&acc, None, test_policy(1, 1))
        .expect_err("a logs durable flush failure must fail the checkpoint");
    let message = format!("{error:#}");
    let height = node.system.current_block_index();
    let watermark = node.logs.watermark();
    let observations = std::mem::take(&mut *observed.observations.lock().expect("observations"));
    drop(observed);
    node.close().await;

    assert!(
        message.contains("durable application-logs flush failed"),
        "unexpected error: {message}"
    );
    assert!(
        height >= 1,
        "the chain flush of the checkpoint still succeeded, so the logs step is what failed"
    );
    assert_eq!(
        watermark, None,
        "the watermark must not advance when the flush that would confirm it failed"
    );
    assert_eq!(
        observations.len(),
        2,
        "the checkpoint's flush plus the best-effort flush of the error path"
    );
    assert!(
        observations[0].stored_records > 0,
        "the records were committed before the flush that failed"
    );
    assert_eq!(
        observations[0].watermark, None,
        "the failing checkpoint flush must not see a promoted watermark"
    );
}

/// The checkpoint order is chain flush, logs commit, logs durable flush, then
/// the watermark, and only then may it be reported successful.
#[tokio::test(flavor = "multi_thread")]
async fn checkpoint_promotes_the_logs_watermark_only_after_the_durable_flush() {
    let root = tempfile::tempdir().expect("temporary directory");
    let store_slot: Arc<Mutex<Option<Arc<ObservedLogsStore>>>> = Arc::new(Mutex::new(None));
    let node = {
        let slot = Arc::clone(&store_slot);
        TestNode::open_with_logs_store(
            root.path(),
            KeyPair::generate().expect("validator keypair"),
            move |inner| {
                let store = Arc::new(ObservedLogsStore::new(
                    inner,
                    Arc::new(Mutex::new(Vec::new())),
                ));
                *slot.lock().expect("store slot") = Some(Arc::clone(&store));
                store as Arc<dyn Store>
            },
        )
    };
    let observed = store_slot
        .lock()
        .expect("store slot")
        .clone()
        .expect("observed logs store");
    observed.watch(&node.logs);
    observed.observations.lock().expect("observations").clear();

    let acc = root.path().join("chain.0.acc");
    write_empty_archive(&acc, &node, 3);
    let summary = node
        .import(&acc, None, test_policy(1, 3))
        .expect("an import whose logs flush succeeds");
    let observations = std::mem::take(&mut *observed.observations.lock().expect("observations"));
    let watermark = node.logs.watermark();
    let tip = node.tip_hash();
    drop(observed);
    node.close().await;

    assert_eq!(
        summary.imported, 3,
        "success is reported only after the checkpoint gates passed"
    );
    assert_eq!(
        observations.len(),
        1,
        "the run is exactly one checkpoint interval"
    );
    assert!(
        observations[0].stored_records > 0,
        "the logs commit must precede the durable flush"
    );
    assert_eq!(
        observations[0].watermark, None,
        "the watermark must still be unadvanced while the flush runs"
    );
    assert_eq!(
        watermark,
        Some((3, tip)),
        "the watermark advances only once the flush succeeded"
    );
}

/// Ten blocks inside one checkpoint interval cost exactly one logs commit.
#[tokio::test(flavor = "multi_thread")]
async fn import_coalesces_application_logs_into_one_commit() {
    let root = tempfile::tempdir().expect("temporary directory");
    let node = TestNode::open(root.path());
    let acc = root.path().join("chain.0.acc");
    write_empty_archive(&acc, &node, 10);

    // The checkpoint interval reaches past the archive, so only the final
    // checkpoint commits and the session closes on an empty pending set.
    let summary = node
        .import(&acc, None, test_policy(0, 10_000))
        .expect("coalesced import");
    let logs = node.logs_dump();
    node.close().await;

    assert_eq!(summary.imported, 10);
    assert_eq!(
        summary.logs.flush_count, 1,
        "one checkpoint interval must cost one logs commit"
    );
    assert_eq!(summary.logs.flushed_records, 10);
    assert!(summary.logs.flushed_bytes > 0);
    assert_eq!(
        summary.logs.pending_records, 0,
        "closing the session must leave nothing pending"
    );
    assert!(
        logs.len() > 10,
        "genesis plus every imported height has a log record, got {}",
        logs.len()
    );
}

/// A checkpoint interval inside the archive commits once per interval, never
/// once per block.
#[tokio::test(flavor = "multi_thread")]
async fn periodic_checkpoints_commit_application_logs_once_each() {
    let root = tempfile::tempdir().expect("temporary directory");
    let node = TestNode::open(root.path());
    let acc = root.path().join("chain.0.acc");
    write_empty_archive(&acc, &node, 9);

    let summary = node
        .import(&acc, None, test_policy(0, 3))
        .expect("import across checkpoints");
    node.close().await;

    assert_eq!(summary.imported, 9);
    assert_eq!(
        summary.logs.flush_count, 3,
        "three checkpoints must cost three logs commits"
    );
    assert_eq!(summary.logs.flushed_records, 9);
    assert_eq!(summary.logs.pending_records, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn acc_importer_rejects_oversized_block_length_before_allocating() {
    let root = tempfile::tempdir().expect("temporary directory");
    let node = TestNode::open(root.path());
    let acc = root.path().join("chain.0.acc");
    {
        let mut file = File::create(&acc).expect("create temp acc chunk");
        file.write_all(&1u32.to_le_bytes()).expect("write start");
        file.write_all(&1u32.to_le_bytes()).expect("write count");
        file.write_all(&u32::MAX.to_le_bytes())
            .expect("write forged block size");
    }

    let err = node
        .import(&acc, None, test_policy(0, 1))
        .expect_err("oversized block length must be rejected before allocating");
    let height = node.system.current_block_index();
    let poisoned = node.system.is_persistence_poisoned();
    node.close().await;

    let message = format!("{err:#}");
    assert!(
        message.contains(&format!("max {MAX_IMPORT_BLOCK_SIZE}")),
        "unexpected error: {message}"
    );
    assert_eq!(height, 0);
    assert!(!poisoned);
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_acc_zip_batched_import_matches_single_block_acc() {
    let validator = KeyPair::generate().expect("validator keypair");
    let root_single = tempfile::tempdir().expect("single tempdir");
    let root_zip = tempfile::tempdir().expect("zip tempdir");
    let node_single = TestNode::open_with_logs_store(root_single.path(), validator.clone(), |s| s);
    let node_zip = TestNode::open_with_logs_store(root_zip.path(), validator, |s| s);

    let acc_path = root_single.path().join("chain.0.acc");
    let zip_path = root_zip.path().join("chain.0.acc.zip");
    write_empty_archive(&acc_path, &node_single, 12);

    // Wrap the exact `.acc` bytes in a deflated `.zip` archive.
    {
        let raw = std::fs::read(&acc_path).expect("read raw acc");
        let zip_file = File::create(&zip_path).expect("create zip");
        let mut writer = zip::ZipWriter::new(zip_file);
        writer
            .start_file("chain.0.acc", zip::write::SimpleFileOptions::default())
            .expect("start zip entry");
        writer.write_all(&raw).expect("write zip entry");
        writer.finish().expect("finish zip");
    }

    let summary_single = node_single
        .import(&acc_path, None, test_policy(0, 10_000))
        .expect("single-block acc import");
    let summary_zip = node_zip
        .import(&zip_path, None, test_policy(5, 10_000))
        .expect("streaming zip batched import");

    assert_eq!(summary_single.imported, 12);
    assert_eq!(summary_zip.imported, 12);
    assert_eq!(summary_single.final_height, 12);
    assert_eq!(summary_zip.final_height, 12);
    assert_eq!(node_single.tip_hash(), node_zip.tip_hash());
    assert_eq!(node_single.chain_dump(), node_zip.chain_dump());
    node_single.close().await;
    node_zip.close().await;
}
