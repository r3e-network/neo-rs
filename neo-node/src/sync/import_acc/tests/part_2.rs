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

#[cfg(feature = "mdbx")]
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

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exchange_recovery_detects_missing_commits_after_mdbx_reopen() {
    use crate::config::NodeRole;
    use crate::keystore::watermark_reconcile::{
        CursorStatus, check_required_indexes, log_startup_watermarks,
    };

    for lag in [1, 3] {
        let root = tempfile::tempdir().unwrap();
        let node = TestNode::open(root.path());
        let tip = 1 + lag;
        let blocks = signed_empty_chain(
            &node.validator,
            node.network,
            node.consensus,
            tip,
            node.tip_hash(),
        );
        let acc = root.path().join("chain.0.acc");
        write_archive(&acc, 1, &blocks);
        node.import(&acc, Some(1), test_policy(2, 10_000)).unwrap();
        let indexed = node.tip_hash();
        assert_eq!(node.logs.watermark(), Some((1, indexed)));

        // Model an interruption between the two store commits without killing
        // a process. The ledger is durable and only the log writes are lost.
        assert_eq!(
            node.logs.begin_persistence_unit(),
            PersistenceUnitOutcome::Started
        );
        for block in &blocks[1..] {
            node.system.persist_block(block.clone()).unwrap();
        }
        node.chain_store.try_flush_durable().unwrap();
        assert!(matches!(
            node.logs.abort_persistence_unit(),
            PersistenceUnitOutcome::Aborted { .. }
        ));
        let validator = node.validator.clone();
        node.close().await;

        let reopened = TestNode::open_with_logs_store(root.path(), validator, |s| s);
        let report = log_startup_watermarks(&reopened.system, Some(&reopened.logs));
        assert_eq!(report.ledger_tip, tip);
        let logs = report
            .entries
            .iter()
            .find(|e| e.name == "ApplicationLogs")
            .unwrap();
        assert_eq!(logs.status, CursorStatus::Behind { lag });
        assert_eq!(reopened.logs.watermark(), Some((1, indexed)));
        for role in [NodeRole::Exchange, NodeRole::Archive] {
            let error = check_required_indexes(&reopened.system, Some(role)).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("ApplicationLogs"), "{message}");
            assert!(message.contains("Restore matching stores"), "{message}");
            assert!(message.contains("skips existing blocks"), "{message}");
        }
        assert_eq!(reopened.logs.watermark(), Some((1, indexed)));
        // Standalone tools and roles with optional indexes keep the historical
        // resume behavior. It cannot recover a gap in the committed prefix.
        check_required_indexes(&reopened.system, None).unwrap();
        check_required_indexes(&reopened.system, Some(NodeRole::Rpc)).unwrap();
        let resumed = reopened.import(&acc, None, test_policy(2, 10_000)).unwrap();
        assert_eq!(resumed.imported, 0);
        assert_eq!(resumed.skipped, u64::from(tip));
        let next = signed_empty_block(
            &reopened.validator,
            reopened.network,
            reopened.consensus,
            tip + 1,
            reopened.tip_hash(),
        );
        reopened.system.persist_block(next).unwrap();
        for block in &blocks[1..] {
            assert!(reopened.logs.get_block_log(&block.hash()).is_none());
        }
        assert_eq!(
            reopened.logs.watermark(),
            Some((tip + 1, reopened.tip_hash()))
        );
        reopened.close().await;
    }
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exchange_recovery_rejects_a_conflicting_cursor_even_with_a_readable_block() {
    use crate::config::NodeRole;
    use crate::keystore::watermark_reconcile::check_required_indexes;

    let root = tempfile::tempdir().unwrap();
    let node = TestNode::open(root.path());
    check_required_indexes(&node.system, Some(NodeRole::Exchange)).unwrap();
    let block = signed_empty_block(
        &node.validator,
        node.network,
        node.consensus,
        1,
        node.tip_hash(),
    );
    let tip = block.hash();
    let records = node.logs.encode_block_logs(&block, &[]).unwrap();
    node.system.persist_block(block).unwrap();
    for cursor in [(1, hash_of(0xab)), (2, tip)] {
        node.logs
            .commit_external_batch(records.clone(), cursor)
            .unwrap();
        node.logs.try_flush_durable().unwrap();
        assert!(node.logs.get_block_log(&tip).is_some());
        let err = check_required_indexes(&node.system, Some(NodeRole::Archive)).unwrap_err();
        assert!(format!("{err:#}").contains("Stored log cursor"), "{err:#}");
        assert_eq!(node.logs.watermark(), Some(cursor));
    }
    node.close().await;
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exchange_recovery_rejects_an_unopenable_logs_store() {
    use crate::config::{ApplicationLogsSection, NodeConfig, NodeRole};
    use crate::startup::services::maybe_enable_application_logs;

    let root = tempfile::tempdir().unwrap();
    let chain = root.path().join("chain");
    let blocked = root.path().join("application-logs");
    std::fs::write(&blocked, b"regular file").unwrap();
    let provider = MdbxStoreProvider::from_storage_config(StorageConfig {
        path: chain.clone(),
        ..Default::default()
    });
    let settings = neo_protocol::ProtocolSettings::testnet();
    let system = NeoSystem::new_with_state_service_deferring_genesis(
        settings.clone(),
        Some(Arc::new(provider)),
        Some(chain.to_str().unwrap().to_owned()),
        None,
    )
    .unwrap();
    let config = NodeConfig {
        role: Some(NodeRole::Exchange),
        application_logs: Some(ApplicationLogsSection {
            enabled: true,
            path: Some(blocked.to_str().unwrap().to_owned()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let error = maybe_enable_application_logs(&config, &settings, &system).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("failed to open ApplicationLogs store"),
        "{error:#}"
    );
    assert!(
        system
            .get_service::<ApplicationLogsService>()
            .unwrap()
            .is_none()
    );
    assert_eq!(std::fs::read(blocked).unwrap(), b"regular file");
    system.shutdown().await.unwrap();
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

    let checkpoint = read_local_checkpoint(&system).expect("local checkpoint");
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
#[cfg(feature = "mdbx")]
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
#[cfg(feature = "mdbx")]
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
#[cfg(feature = "mdbx")]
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
#[cfg(feature = "mdbx")]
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

#[cfg(feature = "mdbx")]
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

#[cfg(feature = "mdbx")]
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

#[cfg(feature = "mdbx")]
fn write_mixed_archives(node_single: &TestNode, acc_path: &Path, zip_path: &Path) {
    use neo_cryptography::MerkleTree;
    use neo_execution::{GasToken, NativeContract, NeoToken};
    use neo_primitives::WitnessScope;
    use neo_protocol::payloads::{Signer, Transaction};
    use neo_vm::ScriptBuilder;

    let build_transfer_tx = |signer: &KeyPair,
                             consensus: UInt160,
                             network: u32,
                             nonce: u32,
                             valid_until: u32,
                             contract: UInt160,
                             to: UInt160,
                             amount: i64| {
        let mut sb = ScriptBuilder::new();
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_push_int(amount);
        sb.emit_push(to.as_byte_slice());
        sb.emit_push(consensus.as_byte_slice());
        sb.emit_push_int(4);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(neo_primitives::CallFlags::ALL.bits() as i64);
        sb.emit_push(b"transfer");
        sb.emit_push(contract.as_byte_slice());
        sb.emit_syscall("System.Contract.Call").expect("syscall");
        sb.emit_opcode(OpCode::ASSERT);

        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_valid_until_block(valid_until);
        tx.set_system_fee(10_000_000);
        // 1-of-1 CheckMultisig costs more than 0.01 GAS once import verifies txs.
        tx.set_network_fee(50_000_000);
        tx.set_script(sb.to_array());
        tx.set_signers(vec![Signer::new(consensus, WitnessScope::CALLED_BY_ENTRY)]);
        let mut sign_data = Vec::with_capacity(36);
        sign_data.extend_from_slice(&network.to_le_bytes());
        sign_data.extend_from_slice(&tx.hash().to_bytes());
        let sig = signer.sign(&sign_data).expect("sign tx");
        let mut invocation = vec![OpCode::PUSHDATA1.byte(), sig.len() as u8];
        invocation.extend_from_slice(&sig);
        let pubkey = signer.get_public_key_point().expect("validator pubkey");
        tx.set_witnesses(vec![Witness::new_with_scripts(
            invocation,
            Contract::create_multi_sig_redeem_script(1, std::slice::from_ref(&pubkey)),
        )]);
        tx
    };

    let sign_block = |signer: &KeyPair,
                      network: u32,
                      consensus: UInt160,
                      index: u32,
                      prev_hash: UInt256,
                      txs: Vec<Transaction>| {
        let mut header = Header::new();
        header.set_index(index);
        header.set_prev_hash(prev_hash);
        header.set_next_consensus(consensus);
        header.set_timestamp(GENESIS_TIMESTAMP_MS + u64::from(index) * 15_000);
        if !txs.is_empty() {
            let hashes: Vec<UInt256> = txs.iter().map(Transaction::hash).collect();
            let root = MerkleTree::compute_root(&hashes).expect("merkle root");
            header.set_merkle_root(root);
        }
        let mut sign_data = Vec::with_capacity(36);
        sign_data.extend_from_slice(&network.to_le_bytes());
        sign_data.extend_from_slice(&header.hash().to_bytes());
        let sig = signer.sign(&sign_data).expect("sign header");
        let mut invocation = vec![OpCode::PUSHDATA1.byte(), sig.len() as u8];
        invocation.extend_from_slice(&sig);
        let pubkey = signer.get_public_key_point().expect("validator pubkey");
        header.witness = Witness::new_with_scripts(
            invocation,
            Contract::create_multi_sig_redeem_script(1, std::slice::from_ref(&pubkey)),
        );
        Block {
            header,
            transactions: txs,
        }
    };

    let validator = &node_single.validator;
    let alice = UInt160::from_bytes(&[0x11; 20]).expect("alice");
    let bob = UInt160::from_bytes(&[0x22; 20]).expect("bob");
    let gas_hash = GasToken::new().hash();
    let neo_hash = NeoToken::new().hash();

    let mut prev_hash = node_single.tip_hash();
    let mut blocks = Vec::new();
    for height in 1..=8u32 {
        let txs = match height {
            // Empty blocks exercising EmptyBatchFastState + StateRootBatchSession
            1 | 2 | 5 | 8 => Vec::new(),
            // GasToken.transfer block exercising SimpleTxFastState
            3 | 6 => vec![build_transfer_tx(
                validator,
                node_single.consensus,
                node_single.network,
                height * 10,
                height + 10,
                gas_hash,
                alice,
                50_000_000,
            )],
            // NeoToken.transfer block triggering GAS bonus claim + canonical VM handoff
            4 | 7 => vec![build_transfer_tx(
                validator,
                node_single.consensus,
                node_single.network,
                height * 10,
                height + 10,
                neo_hash,
                bob,
                1_000,
            )],
            _ => unreachable!(),
        };
        let block = sign_block(
            validator,
            node_single.network,
            node_single.consensus,
            height,
            prev_hash,
            txs,
        );
        prev_hash = block.hash();
        blocks.push(block);
    }

    write_archive(acc_path, 1, &blocks);
    {
        let raw = std::fs::read(acc_path).expect("read mixed acc");
        let zip_file = File::create(zip_path).expect("create mixed zip");
        let mut writer = zip::ZipWriter::new(zip_file);
        writer
            .start_file("mixed.0.acc", zip::write::SimpleFileOptions::default())
            .expect("start zip entry");
        writer.write_all(&raw).expect("write zip entry");
        writer.finish().expect("finish zip");
    }
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_height_mixed_zip_resumes_after_transaction_and_empty_blocks() {
    let raw_root = tempfile::tempdir().unwrap();
    let zip_root = tempfile::tempdir().unwrap();
    let single = TestNode::open(raw_root.path());
    single
        .system
        .set_execution_mode(neo_system::ExecutionMode::Canonical);
    let acc = raw_root.path().join("mixed.acc");
    let zip = zip_root.path().join("mixed.acc.zip");
    write_mixed_archives(&single, &acc, &zip);

    // H3 transfers GAS, H5 is empty after a NEO transfer. Reopen the ZIP
    // importer each time and finish the remaining records without a limit.
    for (previous, limit, height) in [(0, Some(3), 3), (3, Some(5), 5), (5, None, 8)] {
        let batch =
            TestNode::open_with_logs_store(zip_root.path(), single.validator.clone(), |s| s);
        batch
            .system
            .set_execution_mode(neo_system::ExecutionMode::Auto);
        assert_eq!(batch.system.current_block_index(), previous);
        let raw = single.import(&acc, limit, test_policy(0, 10_000)).unwrap();
        let resumed = batch.import(&zip, limit, test_policy(4, 10_000)).unwrap();
        for summary in [raw, resumed] {
            assert_eq!(summary.final_height, height);
            assert_eq!(summary.skipped, u64::from(previous));
            assert_eq!(summary.imported, u64::from(height - previous));
        }
        assert_eq!(batch.tip_hash(), single.tip_hash());
        assert_eq!(batch.chain_dump(), single.chain_dump());
        assert_eq!(batch.logs_dump(), single.logs_dump());
        batch.close().await;
    }
    single.close().await;
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn streaming_acc_zip_mixed_tx_and_empty_batches_match_canonical_single_block() {
    let validator = KeyPair::generate().expect("validator keypair");
    let root_single = tempfile::tempdir().expect("single tempdir");
    let root_zip = tempfile::tempdir().expect("zip tempdir");
    let node_single = TestNode::open_with_logs_store(root_single.path(), validator.clone(), |s| s);
    let node_zip = TestNode::open_with_logs_store(root_zip.path(), validator, |s| s);

    node_single
        .system
        .set_execution_mode(neo_system::ExecutionMode::Canonical);
    node_zip
        .system
        .set_execution_mode(neo_system::ExecutionMode::Auto);

    let acc_path = root_single.path().join("mixed.0.acc");
    let zip_path = root_zip.path().join("mixed.0.acc.zip");
    write_mixed_archives(&node_single, &acc_path, &zip_path);

    let summary_single = node_single
        .import(&acc_path, None, test_policy(0, 10_000))
        .expect("canonical single-block mixed import");
    let summary_zip = node_zip
        .import(&zip_path, None, test_policy(4, 10_000))
        .expect("pipelined zip batched mixed import");

    assert_eq!(summary_single.imported, 8);
    assert_eq!(summary_zip.imported, 8);
    assert_eq!(node_single.tip_hash(), node_zip.tip_hash());
    assert_eq!(
        node_single.chain_dump(),
        node_zip.chain_dump(),
        "mixed empty/GAS/NEO batched zip import must produce bit-identical ledger, balances, and StateRoots"
    );
    assert_eq!(
        node_single.logs_dump(),
        node_zip.logs_dump(),
        "application logs must match identically across batched zip and canonical single-block imports"
    );

    node_single.close().await;
    node_zip.close().await;
}

/// Full 5-store differential parity test comparing canonical single-block
/// import against dual-lane parallel feature replay across Chain + MPT
/// StateRoots + ApplicationLogs + TokensTracker (NEP-17/NEP-11 + history) +
/// persistent StateReads.
#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn dual_lane_parallel_replay_matches_canonical_across_all_five_fura_stores() {
    use neo_cryptography::MerkleTree;
    use neo_execution::{GasToken, NativeContract, NeoToken};
    use neo_primitives::WitnessScope;
    use neo_protocol::payloads::{Signer, Transaction};
    use neo_rpc_server::tokens_tracker::{
        TokensTracker, TokensTrackerService, TokensTrackerSettings,
    };
    use neo_system::StateReadsConfig;
    use neo_vm::ScriptBuilder;
    use std::collections::BTreeMap;

    let build_transfer_tx = |signer: &KeyPair,
                             consensus: UInt160,
                             network: u32,
                             nonce: u32,
                             valid_until: u32,
                             contract: UInt160,
                             to: UInt160,
                             amount: i64| {
        let mut sb = ScriptBuilder::new();
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_push_int(amount);
        sb.emit_push(to.as_byte_slice());
        sb.emit_push(consensus.as_byte_slice());
        sb.emit_push_int(4);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(neo_primitives::CallFlags::ALL.bits() as i64);
        sb.emit_push(b"transfer");
        sb.emit_push(contract.as_byte_slice());
        sb.emit_syscall("System.Contract.Call").expect("syscall");
        sb.emit_opcode(OpCode::ASSERT);

        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_valid_until_block(valid_until);
        tx.set_system_fee(10_000_000);
        // 1-of-1 CheckMultisig costs more than 0.01 GAS once import verifies txs.
        tx.set_network_fee(50_000_000);
        tx.set_script(sb.to_array());
        tx.set_signers(vec![Signer::new(consensus, WitnessScope::CALLED_BY_ENTRY)]);
        let mut sign_data = Vec::with_capacity(36);
        sign_data.extend_from_slice(&network.to_le_bytes());
        sign_data.extend_from_slice(&tx.hash().to_bytes());
        let sig = signer.sign(&sign_data).expect("sign tx");
        let mut invocation = vec![OpCode::PUSHDATA1.byte(), sig.len() as u8];
        invocation.extend_from_slice(&sig);
        let pubkey = signer.get_public_key_point().expect("validator pubkey");
        tx.set_witnesses(vec![Witness::new_with_scripts(
            invocation,
            Contract::create_multi_sig_redeem_script(1, std::slice::from_ref(&pubkey)),
        )]);
        tx
    };

    let sign_block = |signer: &KeyPair,
                      network: u32,
                      consensus: UInt160,
                      index: u32,
                      prev_hash: UInt256,
                      txs: Vec<Transaction>| {
        let mut header = Header::new();
        header.set_index(index);
        header.set_prev_hash(prev_hash);
        header.set_next_consensus(consensus);
        header.set_timestamp(GENESIS_TIMESTAMP_MS + u64::from(index) * 15_000);
        if !txs.is_empty() {
            let hashes: Vec<UInt256> = txs.iter().map(Transaction::hash).collect();
            let root = MerkleTree::compute_root(&hashes).expect("merkle root");
            header.set_merkle_root(root);
        }
        let mut sign_data = Vec::with_capacity(36);
        sign_data.extend_from_slice(&network.to_le_bytes());
        sign_data.extend_from_slice(&header.hash().to_bytes());
        let sig = signer.sign(&sign_data).expect("sign header");
        let mut invocation = vec![OpCode::PUSHDATA1.byte(), sig.len() as u8];
        invocation.extend_from_slice(&sig);
        let pubkey = signer.get_public_key_point().expect("validator pubkey");
        header.witness = Witness::new_with_scripts(
            invocation,
            Contract::create_multi_sig_redeem_script(1, std::slice::from_ref(&pubkey)),
        );
        Block {
            header,
            transactions: txs,
        }
    };

    let attach_fura_features =
        |node: &TestNode, dir: &std::path::Path| -> (Arc<dyn Store>, Arc<dyn Store>) {
            let tracker_path = dir.join("tokens-tracker");
            let tracker_store = node
                .system
                .store_provider()
                .get_store(tracker_path.to_str().unwrap())
                .expect("open tracker store");
            let tracker_settings = TokensTrackerSettings {
                network: node.network,
                track_history: true,
                enabled_trackers: vec!["NEP-17".to_string(), "NEP-11".to_string()],
                ..TokensTrackerSettings::default()
            };
            let tracker = Arc::new(TokensTracker::new(
                tracker_settings.clone(),
                Arc::clone(&tracker_store),
                Arc::clone(&node.system),
            ));
            node.system
                .register_committing_handler(
                    Arc::clone(&tracker) as Arc<dyn CommittingHandler + Send + Sync>
                )
                .expect("register tracker committing");
            node.system
                .register_committed_handler(
                    Arc::clone(&tracker) as Arc<dyn CommittedHandler + Send + Sync>
                )
                .expect("register tracker committed");
            let tracker_service = Arc::new(TokensTrackerService::with_runtime(
                tracker_settings,
                Arc::clone(&tracker_store),
                tracker,
            ));
            node.system
                .add_service::<TokensTrackerService, _>(tracker_service)
                .expect("register tracker service");

            let reads_path = dir.join("state-reads");
            let reads_store = node
                .system
                .store_provider()
                .get_store(reads_path.to_str().unwrap())
                .expect("open state-reads store");
            let state_reads = node.system.state_reads();
            state_reads.set_config(StateReadsConfig {
                max_cached_blocks: 4,
                max_cached_bytes: usize::MAX,
                retention_blocks: None,
            });
            state_reads.set_persistent_store(Arc::clone(&reads_store));
            state_reads.set_enabled(true);
            // Record genesis height 0 explicitly because TestNode::open already persisted genesis.
            state_reads.commit_empty_blocks(std::iter::once(0));

            (tracker_store, reads_store)
        };

    let dump_store = |store: &Arc<dyn Store>| -> BTreeMap<Vec<u8>, Vec<u8>> {
        store
            .snapshot()
            .find(None, SeekDirection::Forward)
            .collect()
    };

    let validator = KeyPair::generate().expect("validator keypair");
    let root_serial = tempfile::tempdir().expect("serial tempdir");
    let root_parallel = tempfile::tempdir().expect("parallel tempdir");
    let node_serial = TestNode::open_with_logs_store(root_serial.path(), validator.clone(), |s| s);
    let node_parallel =
        TestNode::open_with_logs_store(root_parallel.path(), validator.clone(), |s| s);

    let (tracker_serial, reads_serial) = attach_fura_features(&node_serial, root_serial.path());
    let (tracker_parallel, reads_parallel) =
        attach_fura_features(&node_parallel, root_parallel.path());

    node_serial
        .system
        .set_execution_mode(neo_system::ExecutionMode::Canonical);
    node_parallel
        .system
        .set_execution_mode(neo_system::ExecutionMode::Auto);

    let alice = UInt160::from_bytes(&[0x11; 20]).expect("alice");
    let bob = UInt160::from_bytes(&[0x22; 20]).expect("bob");
    let gas_hash = GasToken::new().hash();
    let neo_hash = NeoToken::new().hash();

    let mut prev_hash = node_serial.tip_hash();
    let mut blocks = Vec::new();
    let total_blocks = 24u32;
    for height in 1..=total_blocks {
        let txs = match height {
            3 | 11 | 21 => vec![build_transfer_tx(
                &validator,
                node_serial.consensus,
                node_serial.network,
                height * 10,
                height + 20,
                gas_hash,
                alice,
                50_000_000,
            )],
            4 | 14 | 22 => vec![build_transfer_tx(
                &validator,
                node_serial.consensus,
                node_serial.network,
                height * 10,
                height + 20,
                neo_hash,
                bob,
                1_000,
            )],
            7 | 18 => vec![
                build_transfer_tx(
                    &validator,
                    node_serial.consensus,
                    node_serial.network,
                    height * 10 + 1,
                    height + 20,
                    gas_hash,
                    alice,
                    25_000_000,
                ),
                build_transfer_tx(
                    &validator,
                    node_serial.consensus,
                    node_serial.network,
                    height * 10 + 2,
                    height + 20,
                    gas_hash,
                    bob,
                    15_000_000,
                ),
            ],
            _ => Vec::new(),
        };
        let block = sign_block(
            &validator,
            node_serial.network,
            node_serial.consensus,
            height,
            prev_hash,
            txs,
        );
        prev_hash = block.hash();
        blocks.push(block);
    }

    let acc_path = root_serial.path().join("fura_parity.0.acc");
    write_archive(&acc_path, 1, &blocks);

    // Serial canonical baseline (batching disabled -> single-block canonical).
    let summary_serial = node_serial
        .import(&acc_path, None, test_policy(0, 10))
        .expect("serial canonical import");
    // Dual-lane parallel replay (batching enabled + multiple periodic checkpoints).
    let summary_parallel = node_parallel
        .import(&acc_path, None, test_policy(4, 10))
        .expect("dual-lane parallel replay import");

    assert_eq!(summary_serial.imported, u64::from(total_blocks));
    assert_eq!(summary_parallel.imported, u64::from(total_blocks));
    assert_eq!(node_serial.tip_hash(), node_parallel.tip_hash());

    // 1. Chain store + MPT StateRoots byte-for-byte identical.
    assert_eq!(
        node_serial.chain_dump(),
        node_parallel.chain_dump(),
        "chain store + MPT state roots must match byte-for-byte"
    );

    // 2. ApplicationLogs store byte-for-byte identical.
    assert_eq!(
        node_serial.logs_dump(),
        node_parallel.logs_dump(),
        "application logs must match byte-for-byte"
    );

    // 3. TokensTracker store (NEP-17/NEP-11 balances + history) byte-for-byte identical.
    let serial_tracker_dump = dump_store(&tracker_serial);
    let parallel_tracker_dump = dump_store(&tracker_parallel);
    assert!(
        !serial_tracker_dump.is_empty(),
        "tokens tracker must have indexed transfers and balances"
    );
    assert_eq!(
        serial_tracker_dump, parallel_tracker_dump,
        "tokens tracker balances and history must match byte-for-byte"
    );
    for node in [&node_serial, &node_parallel] {
        let tracker = node
            .system
            .get_service::<TokensTrackerService>()
            .unwrap()
            .unwrap();
        let cursor = tracker.try_persisted_checkpoint().unwrap().unwrap();
        assert!(cursor.verifies(node.network, total_blocks, node.tip_hash()));
    }

    // 4. StateReads exact equality at every height 0..=total_blocks + fail-closed beyond tip.
    let sr_serial = node_serial.system.state_reads();
    let sr_parallel = node_parallel.system.state_reads();
    assert_eq!(
        sr_serial.contiguous_completed_height(),
        Some(total_blocks),
        "serial state_reads must cover 0..={total_blocks}"
    );
    assert_eq!(
        sr_parallel.contiguous_completed_height(),
        Some(total_blocks),
        "parallel state_reads must cover 0..={total_blocks}"
    );
    for h in 0..=total_blocks {
        let a = sr_serial
            .get_block(h)
            .unwrap_or_else(|| panic!("serial state_reads missing height {h}"));
        let b = sr_parallel
            .get_block(h)
            .unwrap_or_else(|| panic!("parallel state_reads missing height {h}"));
        assert_eq!(
            a.reads,
            b.reads,
            "state_reads mismatch at height {h}: serial={} keys, parallel={} keys",
            a.reads.len(),
            b.reads.len()
        );
        let is_empty_block = h == 0 || blocks[(h - 1) as usize].transactions.is_empty();
        if is_empty_block {
            assert!(
                b.reads.is_empty(),
                "empty block {h} must have empty state_reads, got {}",
                b.reads.len()
            );
        } else {
            assert!(
                !b.reads.is_empty(),
                "tx block {h} must capture non-empty state_reads"
            );
        }
    }
    assert!(sr_parallel.get_block(total_blocks + 1).is_none());

    // 5. Persistent state_reads DB stores ONLY non-empty blocks + compact `b"R"` range table.
    let serial_reads_disk = dump_store(&reads_serial);
    let parallel_reads_disk = dump_store(&reads_parallel);
    assert_eq!(
        serial_reads_disk, parallel_reads_disk,
        "persisted state_reads MDBX stores must match byte-for-byte"
    );
    let expected_non_empty_blocks = blocks.iter().filter(|b| !b.transactions.is_empty()).count();
    assert_eq!(
        parallel_reads_disk.len(),
        expected_non_empty_blocks + 1,
        "state_reads store must only contain non-empty block entries plus 1 compact range key"
    );

    // 6. StateReadsService enabled state was properly restored after import.
    assert!(node_parallel.system.state_reads().is_enabled());

    node_serial.close().await;
    node_parallel.close().await;
}

#[cfg(feature = "mdbx")]
#[tokio::test]
async fn dual_lane_parallel_replay_sliding_window_retention_skips_ancient_logs_and_reads() {
    use neo_cryptography::MerkleTree;
    use neo_execution::native::{GasToken, NativeContract, NeoToken};
    use neo_primitives::WitnessScope;
    use neo_protocol::payloads::{Signer, Transaction};
    use neo_rpc_server::tokens_tracker::{
        TokensTracker, TokensTrackerService, TokensTrackerSettings,
    };
    use neo_system::StateReadsConfig;
    use neo_vm::ScriptBuilder;
    use std::collections::BTreeMap;

    let build_transfer_tx = |signer: &KeyPair,
                             consensus: UInt160,
                             network: u32,
                             nonce: u32,
                             valid_until: u32,
                             contract: UInt160,
                             to: UInt160,
                             amount: i64| {
        let mut sb = ScriptBuilder::new();
        sb.emit_opcode(OpCode::PUSHNULL);
        sb.emit_push_int(amount);
        sb.emit_push(to.as_byte_slice());
        sb.emit_push(consensus.as_byte_slice());
        sb.emit_push_int(4);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(neo_primitives::CallFlags::ALL.bits() as i64);
        sb.emit_push(b"transfer");
        sb.emit_push(contract.as_byte_slice());
        sb.emit_syscall("System.Contract.Call").expect("syscall");
        sb.emit_opcode(OpCode::ASSERT);

        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_valid_until_block(valid_until);
        tx.set_system_fee(10_000_000);
        // 1-of-1 CheckMultisig costs more than 0.01 GAS once import verifies txs.
        tx.set_network_fee(50_000_000);
        tx.set_script(sb.to_array());
        tx.set_signers(vec![Signer::new(consensus, WitnessScope::CALLED_BY_ENTRY)]);
        let mut sign_data = Vec::with_capacity(36);
        sign_data.extend_from_slice(&network.to_le_bytes());
        sign_data.extend_from_slice(&tx.hash().to_bytes());
        let sig = signer.sign(&sign_data).expect("sign tx");
        let mut invocation = vec![OpCode::PUSHDATA1.byte(), sig.len() as u8];
        invocation.extend_from_slice(&sig);
        let pubkey = signer.get_public_key_point().expect("validator pubkey");
        tx.set_witnesses(vec![Witness::new_with_scripts(
            invocation,
            Contract::create_multi_sig_redeem_script(1, std::slice::from_ref(&pubkey)),
        )]);
        tx
    };

    let sign_block = |signer: &KeyPair,
                      network: u32,
                      consensus: UInt160,
                      index: u32,
                      prev_hash: UInt256,
                      txs: Vec<Transaction>| {
        let mut header = Header::new();
        header.set_index(index);
        header.set_prev_hash(prev_hash);
        header.set_next_consensus(consensus);
        header.set_timestamp(GENESIS_TIMESTAMP_MS + u64::from(index) * 15_000);
        if !txs.is_empty() {
            let hashes: Vec<UInt256> = txs.iter().map(Transaction::hash).collect();
            let root = MerkleTree::compute_root(&hashes).expect("merkle root");
            header.set_merkle_root(root);
        }
        let mut sign_data = Vec::with_capacity(36);
        sign_data.extend_from_slice(&network.to_le_bytes());
        sign_data.extend_from_slice(&header.hash().to_bytes());
        let sig = signer.sign(&sign_data).expect("sign header");
        let mut invocation = vec![OpCode::PUSHDATA1.byte(), sig.len() as u8];
        invocation.extend_from_slice(&sig);
        let pubkey = signer.get_public_key_point().expect("validator pubkey");
        header.witness = Witness::new_with_scripts(
            invocation,
            Contract::create_multi_sig_redeem_script(1, std::slice::from_ref(&pubkey)),
        );
        Block {
            header,
            transactions: txs,
        }
    };

    let attach_features =
        |node: &TestNode, dir: &std::path::Path, sr_retention: Option<u32>| -> Arc<dyn Store> {
            let tracker_path = dir.join("tokens-tracker");
            let tracker_store = node
                .system
                .store_provider()
                .get_store(tracker_path.to_str().unwrap())
                .expect("open tracker store");
            let tracker_settings = TokensTrackerSettings {
                network: node.network,
                track_history: true,
                enabled_trackers: vec!["NEP-17".to_string(), "NEP-11".to_string()],
                ..TokensTrackerSettings::default()
            };
            let tracker = Arc::new(TokensTracker::new(
                tracker_settings.clone(),
                Arc::clone(&tracker_store),
                Arc::clone(&node.system),
            ));
            node.system
                .register_committing_handler(
                    Arc::clone(&tracker) as Arc<dyn CommittingHandler + Send + Sync>
                )
                .expect("register tracker committing");
            node.system
                .register_committed_handler(
                    Arc::clone(&tracker) as Arc<dyn CommittedHandler + Send + Sync>
                )
                .expect("register tracker committed");
            let tracker_service = Arc::new(TokensTrackerService::with_runtime(
                tracker_settings,
                Arc::clone(&tracker_store),
                tracker,
            ));
            node.system
                .add_service::<TokensTrackerService, _>(tracker_service)
                .expect("register tracker service");

            let reads_path = dir.join("state-reads");
            let reads_store = node
                .system
                .store_provider()
                .get_store(reads_path.to_str().unwrap())
                .expect("open state-reads store");
            let state_reads = node.system.state_reads();
            state_reads.set_config(StateReadsConfig {
                max_cached_blocks: 4,
                max_cached_bytes: usize::MAX,
                retention_blocks: sr_retention,
            });
            state_reads.set_persistent_store(reads_store);
            state_reads.set_enabled(true);
            if sr_retention.is_none() {
                state_reads.commit_empty_blocks(std::iter::once(0));
            }

            tracker_store
        };

    let dump_store = |store: &Arc<dyn Store>| -> BTreeMap<Vec<u8>, Vec<u8>> {
        store
            .snapshot()
            .find(None, SeekDirection::Forward)
            .collect()
    };

    let validator = KeyPair::generate().expect("validator keypair");
    let root_full = tempfile::tempdir().expect("full tempdir");
    let root_windowed = tempfile::tempdir().expect("windowed tempdir");
    let node_full = TestNode::open_with_logs_store(root_full.path(), validator.clone(), |s| s);
    let node_windowed = TestNode::open_with_logs_store_and_retention(
        root_windowed.path(),
        validator.clone(),
        Some(8),
        |s| s,
    );

    let tracker_full = attach_features(&node_full, root_full.path(), None);
    let tracker_windowed = attach_features(&node_windowed, root_windowed.path(), Some(6));

    let alice = UInt160::from_bytes(&[0x11; 20]).expect("alice");
    let bob = UInt160::from_bytes(&[0x22; 20]).expect("bob");
    let gas_hash = GasToken::new().hash();
    let neo_hash = NeoToken::new().hash();

    let genesis_hash = node_full.tip_hash();
    let mut prev_hash = genesis_hash;
    let mut blocks = Vec::new();
    let total_blocks = 24u32;
    for height in 1..=total_blocks {
        let txs = match height {
            3 | 11 | 18 | 21 => vec![build_transfer_tx(
                &validator,
                node_full.consensus,
                node_full.network,
                height * 10,
                height + 20,
                gas_hash,
                alice,
                50_000_000,
            )],
            4 | 14 | 22 => vec![build_transfer_tx(
                &validator,
                node_full.consensus,
                node_full.network,
                height * 10,
                height + 20,
                neo_hash,
                bob,
                1_000,
            )],
            _ => Vec::new(),
        };
        let block = sign_block(
            &validator,
            node_full.network,
            node_full.consensus,
            height,
            prev_hash,
            txs,
        );
        prev_hash = block.hash();
        blocks.push(block);
    }

    let acc_path = root_full.path().join("windowed_parity.0.acc");
    write_archive(&acc_path, 1, &blocks);

    let summary_full = node_full
        .import(&acc_path, None, test_policy(4, 10))
        .expect("full import");
    let summary_windowed = node_windowed
        .import(&acc_path, None, test_policy(4, 10))
        .expect("windowed import");

    assert_eq!(summary_full.imported, u64::from(total_blocks));
    assert_eq!(summary_windowed.imported, u64::from(total_blocks));

    // Chain + MPT StateRoot + full-history TokensTracker must stay 100% byte-for-byte identical.
    assert_eq!(node_full.chain_dump(), node_windowed.chain_dump());
    assert_eq!(dump_store(&tracker_full), dump_store(&tracker_windowed));

    // ApplicationLogs retention_blocks = 8 at tip 24 => retain 17..=24, skip/prune 0..=16.
    assert!(
        node_windowed.logs.get_block_log(&genesis_hash).is_none(),
        "genesis log below sliding window must be pruned once tail commits"
    );
    for block in &blocks {
        let h = block.index();
        let bh = block.hash();
        if h <= 16 {
            assert!(
                node_windowed.logs.get_block_log(&bh).is_none(),
                "block log at height {h} below retention window must be absent"
            );
            for tx in &block.transactions {
                assert!(
                    node_windowed.logs.get_transaction_log(&tx.hash()).is_none(),
                    "tx log at height {h} below retention window must be absent"
                );
            }
        } else {
            assert_eq!(
                node_windowed.logs.get_block_log(&bh),
                node_full.logs.get_block_log(&bh),
                "retained block log at height {h} must match full canonical log"
            );
            for tx in &block.transactions {
                assert_eq!(
                    node_windowed.logs.get_transaction_log(&tx.hash()),
                    node_full.logs.get_transaction_log(&tx.hash()),
                    "retained tx log at height {h} must match full canonical log"
                );
            }
        }
    }

    // StateReads retention_blocks = 6 at tip 24 => retain 19..=24, fail-closed None for 0..=18.
    let sr_full = node_full.system.state_reads();
    let sr_windowed = node_windowed.system.state_reads();
    for h in 0..=total_blocks {
        if h <= 18 {
            assert!(
                sr_windowed.get_block(h).is_none(),
                "state_reads at height {h} below retention window must fail closed (None)"
            );
        } else {
            let expected = sr_full.get_block(h).expect("full state_reads");
            let actual = sr_windowed
                .get_block(h)
                .unwrap_or_else(|| panic!("retained state_reads missing at height {h}"));
            assert_eq!(actual.reads, expected.reads, "state_reads mismatch at {h}");
        }
    }

    node_full.close().await;
    node_windowed.close().await;
}
