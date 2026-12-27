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

#[test]
fn offset_index_resumes_at_first_unpersisted_block() {
    let (_temp, acc_path, _index_path) = write_acc_and_index();
    let resume = indexed_resume_position(&acc_path, 10, 3, 11)
        .expect("valid offset index")
        .expect("indexed resume");

    assert_eq!(resume.first_item, 2);
    assert_eq!(resume.skipped, 2);
    let mut acc = File::open(&acc_path).expect("open ACC");
    acc.seek(SeekFrom::Start(resume.offset))
        .expect("seek to resume block");
    let mut size = [0u8; 4];
    acc.read_exact(&mut size).expect("resume block size");
    assert_eq!(u32::from_le_bytes(size), 1);
}

#[test]
fn stale_offset_index_is_rejected() {
    let (_temp, acc_path, index_path) = write_acc_and_index();
    let mut index = std::fs::OpenOptions::new()
        .write(true)
        .open(&index_path)
        .expect("open index");
    index
        .seek(SeekFrom::Start(8))
        .and_then(|_| index.write_all(&99u32.to_le_bytes()))
        .expect("corrupt index start");

    let error =
        indexed_resume_position(&acc_path, 10, 3, 11).expect_err("stale index must not be trusted");
    assert!(error.to_string().contains("stale or invalid"));
}

#[tokio::test]
async fn stop_height_already_reached_imports_zero_blocks() {
    let system = memory_system();
    let start_height = system.current_block_index();

    // The header declares three records but no payload bytes follow it, so
    // any attempt to read a record would fail. Returning a summary is
    // therefore proof that the importer stopped before touching the
    // archive.
    let temp = tempfile::tempdir().expect("temporary directory");
    let acc_path = temp.path().join("chain.0.acc");
    {
        let mut acc = File::create(&acc_path).expect("create ACC");
        acc.write_all(&start_height.to_le_bytes())
            .expect("ACC start");
        acc.write_all(&3u32.to_le_bytes()).expect("ACC count");
    }

    let summary = import_acc_file_until(&system, &acc_path, None, Some(start_height))
        .expect("a stop height that is already met must not fail");

    assert_eq!(summary.imported, 0);
    assert_eq!(summary.skipped, 0);
    assert_eq!(summary.declared_start, start_height);
    assert_eq!(summary.declared_count, 3);
    assert_eq!(summary.final_height, start_height);
    assert_eq!(summary.elapsed_secs, 0.0);
    assert_eq!(summary.counters, ImportCounters::default());
    assert_eq!(summary.fast_path, FastPathDeltas::default());
    assert_eq!(summary.parallel, ParallelDeltas::default());
    assert_eq!(summary.profile.state_label(), "disabled");
    assert_eq!(system.current_block_index(), start_height);
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_height_rejects_a_declared_gap_without_reading_past_the_limit() {
    let root = tempfile::tempdir().unwrap();
    let node = TestNode::open(root.path());
    let acc = root.path().join("chain.2.acc");
    // The header alone proves that block one is missing. Reading the first
    // out-of-range record would instead fail with a short read.
    std::fs::write(&acc, [2u32.to_le_bytes(), 1u32.to_le_bytes()].concat()).unwrap();
    let before = (node.chain_dump(), node.logs_dump());
    let results = [0, 4].map(|cap| node.import(&acc, Some(1), test_policy(cap, 10_000)));
    let after = (node.chain_dump(), node.logs_dump());
    node.close().await;

    assert_eq!(after, before);
    let outcomes = results.map(|result| match result {
        Ok(summary) => format!("accepted at H{}", summary.final_height),
        Err(err) => format!("{err:#}"),
    });
    assert!(
        outcomes
            .iter()
            .all(|result| result.contains("import sequence gap")),
        "single={} batch={}",
        outcomes[0],
        outcomes[1]
    );
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_height_resume_rejects_a_bad_index_and_allows_same_node_retry() {
    let root = tempfile::tempdir().unwrap();
    let node = TestNode::open(root.path());
    let acc = root.path().join("chain.0.acc");
    let offsets = root.path().join("chain.0.acc.offsets");
    write_empty_archive(&acc, &node, 3);
    let policy = test_policy(4, 10_000);
    let first = node.import(&acc, Some(1), policy).unwrap();
    assert_eq!((first.final_height, first.imported), (1, 1));
    let before = (node.chain_dump(), node.logs_dump());
    std::fs::write(&offsets, b"truncated").unwrap();

    // An already reached limit must not even consult the resume index.
    for limit in [0, 1] {
        let summary = node.import(&acc, Some(limit), policy).unwrap();
        assert_eq!(
            (summary.final_height, summary.imported, summary.skipped),
            (1, 0, 0)
        );
    }
    let err = node
        .import(&acc, Some(2), policy)
        .expect_err("bad offset index");
    assert!(
        format!("{err:#}").contains("offset index length"),
        "{err:#}"
    );
    let after = (node.chain_dump(), node.logs_dump());
    let fast_sync = node.system.context().is_fast_sync_mode();
    let logs_active = node.logs.import_session_active();
    std::fs::remove_file(&offsets).unwrap();
    let retry = node.import(&acc, Some(2), policy);
    node.close().await;

    assert_eq!(after, before);
    assert!(
        !fast_sync && !logs_active,
        "fast_sync={fast_sync} logs_active={logs_active}"
    );
    let summary = retry.expect("retry without the rejected index");
    assert_eq!(
        (summary.final_height, summary.imported, summary.skipped),
        (2, 1, 1)
    );
}

#[test]
fn persisted_checkpoint_must_carry_the_exact_accepted_hash() {
    let accepted = hash_of(0x11);
    let error = verify_persisted_checkpoint(
        "unit-test",
        "disk",
        7,
        &accepted,
        PersistedCheckpoint {
            height: 7,
            hash: hash_of(0x22),
        },
    )
    .expect_err("a different hash at the right height must be rejected");

    let message = error.to_string();
    assert!(
        message.contains("block hash"),
        "unexpected error: {message}"
    );
    assert!(
        message.contains("does not match the last accepted block hash"),
        "unexpected error: {message}"
    );
}

#[test]
fn persisted_checkpoint_must_carry_the_accepted_height() {
    let accepted = hash_of(0x11);
    let error = verify_persisted_checkpoint(
        "unit-test",
        "local",
        7,
        &accepted,
        PersistedCheckpoint {
            height: 6,
            hash: accepted,
        },
    )
    .expect_err("a stale height must be rejected");

    assert!(
        error
            .to_string()
            .contains("does not match the last accepted block height"),
        "unexpected error: {error}"
    );
}

#[test]
fn persisted_checkpoint_matching_height_and_hash_is_accepted() {
    let accepted = hash_of(0x11);
    verify_persisted_checkpoint(
        "unit-test",
        "disk",
        7,
        &accepted,
        PersistedCheckpoint {
            height: 7,
            hash: accepted,
        },
    )
    .expect("the accepted block checkpoint must verify");
}

#[tokio::test]
async fn checkpoint_success_requires_a_durable_flush() {
    let system = memory_system();
    let expected = read_local_checkpoint(&system).expect("local checkpoint");

    // A best-effort `flush()` would silently succeed here; only the
    // fallible durable flush rejects a backend without durable writes.
    let error = flush_and_verify_checkpoint(
        &system,
        None,
        expected.height,
        &expected.hash,
        0,
        0,
        "unit-test",
    )
    .expect_err("a store without durable flush support must not report a checkpoint");

    assert!(
        error
            .to_string()
            .contains("durable chain-store flush failed"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn local_checkpoint_tracks_the_persisted_genesis_tip() {
    let system = memory_system();
    let checkpoint = read_local_checkpoint(&system).expect("local checkpoint");
    assert_eq!(checkpoint.height, system.current_block_index());

    let mut genesis = neo_execution::ledger::create_genesis_block(system.settings());
    assert_eq!(checkpoint.hash, genesis.hash());
}

#[tokio::test]
async fn persistence_profiling_is_disabled_until_explicitly_requested() {
    let system = memory_system();
    let stats = system.execution_stats();
    let start = stats.profile_snapshot();
    assert!(!start.enabled);

    // Every requested stage collapses to a labelled zero rather than an
    // implied "measured zero cost" when profiling is off.
    let deltas = PersistenceProfileDeltas::between(&start, &stats.profile_snapshot());
    assert_eq!(deltas.state_label(), "disabled");
    assert_eq!(deltas.blocks, 0);
    assert_eq!(deltas.transaction_executions, 0);
    assert_eq!(deltas.snapshot_open_nanos, 0);
    assert_eq!(deltas.on_persist_nanos, 0);
    assert_eq!(deltas.transaction_loop_nanos, 0);
    assert_eq!(deltas.post_persist_nanos, 0);
    assert_eq!(deltas.participant_precommit_nanos, 0);
    assert_eq!(deltas.store_commit_nanos, 0);
    assert!(!stats.profile_snapshot().enabled);
}

/// A batched import must produce exactly the storage, state roots, receipts
/// and application logs that the same blocks produce when persisted alone.
#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn batched_empty_import_matches_single_block_import() {
    let single_root = tempfile::tempdir().expect("temporary directory");
    // Both nodes share one validator: its key is part of genesis state, so two
    // independently generated ones would leave different stores by design.
    let validator = KeyPair::generate().expect("validator keypair");
    let single =
        TestNode::open_with_logs_store(single_root.path(), validator.clone(), |store| store);
    let single_acc = single_root.path().join("chain.0.acc");
    write_empty_archive(&single_acc, &single, 7);
    let single_summary = single
        .import(&single_acc, None, test_policy(0, 10_000))
        .expect("single-block import");
    let single_storage = single.chain_dump();
    let single_logs = single.logs_dump();
    single.close().await;

    let batched_root = tempfile::tempdir().expect("temporary directory");
    let batched = TestNode::open_with_logs_store(batched_root.path(), validator, |store| store);
    let batched_acc = batched_root.path().join("chain.0.acc");
    write_empty_archive(&batched_acc, &batched, 7);
    let batched_summary = batched
        .import(&batched_acc, None, test_policy(3, 10_000))
        .expect("batched import");
    let batched_storage = batched.chain_dump();
    let batched_logs = batched.logs_dump();
    batched.close().await;

    assert_eq!(single_summary.imported, 7);
    assert_eq!(single_summary.counters.empty_block_batches, 0);
    assert_eq!(single_summary.counters.batched_empty_blocks, 0);
    assert_eq!(batched_summary.imported, 7);
    assert_eq!(batched_summary.final_height, single_summary.final_height);
    assert_eq!(batched_summary.counters.empty_blocks, 7);
    // Seven blocks with a cap of three drain as 3 + 3 + 1, so only the two
    // multi-block write-backs count as batches.
    assert_eq!(batched_summary.counters.empty_block_batches, 2);
    assert_eq!(batched_summary.counters.batched_empty_blocks, 6);

    assert_eq!(
        single_storage, batched_storage,
        "a batched import must leave byte-identical chain and state storage"
    );
    // Guard against a comparison that passes because both dumps are empty.
    assert!(
        single_storage.len() > 20,
        "the chain store must hold the imported chain, got {} keys",
        single_storage.len()
    );
    assert!(
        !single_logs.is_empty(),
        "the run must produce application logs to compare"
    );
    assert_eq!(
        single_logs, batched_logs,
        "a batched import must leave byte-identical application logs"
    );
    assert!(
        single_logs.len() > 7,
        "every imported height plus genesis must have a log record"
    );
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn empty_run_is_persisted_exactly_at_the_cap() {
    let exact_root = tempfile::tempdir().expect("temporary directory");
    let exact = TestNode::open(exact_root.path());
    let exact_acc = exact_root.path().join("chain.0.acc");
    write_empty_archive(&exact_acc, &exact, 4);
    let exact_summary = exact
        .import(&exact_acc, None, test_policy(4, 10_000))
        .expect("import at the cap");
    exact.close().await;

    assert_eq!(exact_summary.imported, 4);
    assert_eq!(exact_summary.counters.empty_block_batches, 1);
    assert_eq!(exact_summary.counters.batched_empty_blocks, 4);

    // One block beyond the cap splits into a full batch and a single block.
    let overflow_root = tempfile::tempdir().expect("temporary directory");
    let overflow = TestNode::open(overflow_root.path());
    let overflow_acc = overflow_root.path().join("chain.0.acc");
    write_empty_archive(&overflow_acc, &overflow, 5);
    let overflow_summary = overflow
        .import(&overflow_acc, None, test_policy(4, 10_000))
        .expect("import past the cap");
    overflow.close().await;

    assert_eq!(overflow_summary.imported, 5);
    assert_eq!(overflow_summary.counters.empty_block_batches, 1);
    assert_eq!(overflow_summary.counters.batched_empty_blocks, 4);
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn checkpoint_boundary_splits_a_run_below_the_cap() {
    let root = tempfile::tempdir().expect("temporary directory");
    let node = TestNode::open(root.path());
    let acc = root.path().join("chain.0.acc");
    write_empty_archive(&acc, &node, 7);

    // A cap of four would carry all seven blocks in two write-backs
    // (4 + 3). The checkpoint interval of three is what makes the run end at
    // three: a checkpoint is never crossed by a batch.
    let summary = node
        .import(&acc, None, test_policy(4, 3))
        .expect("import across checkpoints");
    node.close().await;

    assert_eq!(summary.imported, 7);
    assert_eq!(summary.counters.empty_block_batches, 2);
    assert_eq!(summary.counters.batched_empty_blocks, 6);
    assert_eq!(summary.final_height, 7);
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn stop_height_inside_a_run_drains_only_up_to_the_limit() {
    let root = tempfile::tempdir().expect("temporary directory");
    let node = TestNode::open(root.path());
    let acc = root.path().join("chain.0.acc");
    write_empty_archive(&acc, &node, 6);

    // A cap of six would persist the whole archive in one write-back; the
    // stop height truncates the run at the third block instead.
    let summary = node
        .import(&acc, Some(3), test_policy(6, 10_000))
        .expect("import up to the stop height");
    let tip = node.tip_hash();
    node.close().await;

    assert_eq!(summary.imported, 3);
    assert_eq!(summary.final_height, 3);
    assert_eq!(summary.counters.empty_block_batches, 1);
    assert_eq!(summary.counters.batched_empty_blocks, 3);
    assert_ne!(tip, UInt256::default());
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_breaks_the_predecessor_chain_is_rejected_before_persistence() {
    let root = tempfile::tempdir().expect("temporary directory");
    let node = TestNode::open(root.path());
    let acc = root.path().join("chain.0.acc");
    let mut blocks = signed_empty_chain(
        &node.validator,
        node.network,
        node.consensus,
        4,
        node.tip_hash(),
    );
    // Block two now names a predecessor that is not block one, so the run is
    // not a linked chain even though every height is present.
    blocks[1].header.set_prev_hash(hash_of(0xEE));
    write_archive(&acc, 1, &blocks);

    let registers_before = node.logs_dump().len();
    let error = node
        .import(&acc, None, test_policy(4, 10_000))
        .expect_err("a broken predecessor chain must be rejected");
    let poisoned = node.system.is_persistence_poisoned();
    let height = node.system.current_block_index();
    let registers_after = node.logs_dump().len();
    node.close().await;

    // `{:#}` keeps the whole anyhow context chain, which is where the
    // rejected predecessor link is reported.
    let message = format!("{error:#}");
    assert!(
        message.contains("does not extend"),
        "unexpected error: {message}"
    );
    assert!(
        !poisoned,
        "a preflight rejection must not poison the system"
    );
    assert_eq!(height, 0, "no block of the rejected run may be accepted");
    assert!(
        registers_before > 0,
        "genesis must already have produced an application log"
    );
    assert_eq!(
        registers_after, registers_before,
        "a rejected run must not add application logs to the ones genesis produced"
    );
}

/// An archive record that is not a block signed by this chain's validators is
/// data from whoever produced the file: none of it may reach storage, on the
/// single-block path or inside a write-back run.
#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn a_block_without_a_validator_signature_is_rejected_before_persistence() {
    // Single-block path: the header carries no signature at all.
    let unsigned_root = tempfile::tempdir().expect("temporary directory");
    let unsigned = TestNode::open(unsigned_root.path());
    let unsigned_acc = unsigned_root.path().join("chain.0.acc");
    write_archive(&unsigned_acc, 1, &[empty_block(1, unsigned.tip_hash())]);
    let error = unsigned
        .import(&unsigned_acc, None, test_policy(0, 10_000))
        .expect_err("an unsigned archive block must be rejected");
    let height = unsigned.system.current_block_index();
    let poisoned = unsigned.system.is_persistence_poisoned();
    unsigned.close().await;

    let message = format!("{error:#}");
    assert!(
        message.contains("imported block 1 failed header verification"),
        "unexpected error: {message}"
    );
    assert_eq!(height, 0, "the unsigned block must not be persisted");
    assert!(
        !poisoned,
        "a rejected archive record must not poison the system"
    );

    // Write-back run: blocks one, two and four are genuine, block three is
    // signed by a key that is not a validator of this chain.
    let foreign_root = tempfile::tempdir().expect("temporary directory");
    let foreign = TestNode::open(foreign_root.path());
    let outsider = KeyPair::generate().expect("outsider keypair");
    let mut blocks = signed_empty_chain(
        &foreign.validator,
        foreign.network,
        foreign.consensus,
        4,
        foreign.tip_hash(),
    );
    let genuine_predecessor = blocks[1].hash();
    blocks[2] = signed_empty_block(
        &outsider,
        foreign.network,
        foreign.consensus,
        3,
        genuine_predecessor,
    );
    blocks[3] = signed_empty_block(
        &foreign.validator,
        foreign.network,
        foreign.consensus,
        4,
        blocks[2].hash(),
    );
    let foreign_acc = foreign_root.path().join("chain.0.acc");
    write_archive(&foreign_acc, 1, &blocks);
    let error = foreign
        .import(&foreign_acc, None, test_policy(4, 10_000))
        .expect_err("a foreign-signed archive block must be rejected");
    let height = foreign.system.current_block_index();
    foreign.close().await;

    let message = format!("{error:#}");
    assert!(
        message.contains("imported block 3 failed header verification"),
        "unexpected error: {message}"
    );
    assert_eq!(
        height, 0,
        "the genuine blocks before the foreign one must not be persisted either"
    );
}

/// Header preverify on a batched chunk only proves the header witness. An
/// unsigned transaction in a later block of that chunk must still fail import
/// and leave the chain height unchanged, on both the batched and serial paths.
#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn a_batched_chunk_with_an_unsigned_transaction_is_rejected_before_persistence() {
    async fn reject_unsigned_tx_in_block_two(policy: ImportDrainPolicy, expected_height: u32) {
        let root = tempfile::tempdir().expect("temporary directory");
        let node = TestNode::open(root.path());
        let mut blocks = signed_empty_chain(
            &node.validator,
            node.network,
            node.consensus,
            3,
            node.tip_hash(),
        );
        blocks[1] = signed_block_with_unsigned_tx(
            &node.validator,
            node.network,
            node.consensus,
            2,
            blocks[0].hash(),
        );
        blocks[2] = signed_empty_block(
            &node.validator,
            node.network,
            node.consensus,
            3,
            blocks[1].hash(),
        );
        let acc = root.path().join("chain.0.acc");
        write_archive(&acc, 1, &blocks);
        let error = node
            .import(&acc, None, policy)
            .expect_err("an unsigned transaction in a signed block must be rejected");
        let height = node.system.current_block_index();
        let poisoned = node.system.is_persistence_poisoned();
        node.close().await;

        let message = format!("{error:#}");
        assert!(
            message.contains("imported block 2 failed transaction verification"),
            "unexpected error: {message}"
        );
        assert_eq!(
            height, expected_height,
            "the unsigned transaction must not advance the chain past the last accepted block"
        );
        assert!(
            !poisoned,
            "a rejected archive record must not poison the system"
        );
    }

    // A batched write-back verifies the whole run before persist, so height
    // stays at genesis. The serial path may already have accepted block 1.
    reject_unsigned_tx_in_block_two(test_policy(4, 10_000), 0).await;
    reject_unsigned_tx_in_block_two(test_policy(0, 10_000), 1).await;
}

/// Signs a funded transaction the archive importer will accept at `valid_until`.
fn signed_consensus_tx(
    signer: &KeyPair,
    network: u32,
    consensus: UInt160,
    nonce: u32,
    valid_until: u32,
) -> neo_protocol::payloads::Transaction {
    use neo_primitives::WitnessScope;
    use neo_protocol::payloads::{Signer, Transaction};

    let mut tx = Transaction::new();
    tx.set_nonce(nonce);
    tx.set_valid_until_block(valid_until);
    tx.set_system_fee(1_000_000);
    tx.set_network_fee(50_000_000);
    tx.set_script(vec![OpCode::NOP.byte()]);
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
}

fn signed_block_with_txs(
    signer: &KeyPair,
    network: u32,
    consensus: UInt160,
    index: u32,
    prev_hash: UInt256,
    txs: Vec<neo_protocol::payloads::Transaction>,
) -> Block {
    use neo_cryptography::MerkleTree;

    let mut block = empty_block(index, prev_hash);
    block
        .header
        .set_timestamp(GENESIS_TIMESTAMP_MS + u64::from(index) * 15_000);
    block.header.set_next_consensus(consensus);
    if !txs.is_empty() {
        let hashes: Vec<UInt256> = txs
            .iter()
            .map(neo_protocol::payloads::Transaction::hash)
            .collect();
        let root = MerkleTree::compute_root(&hashes).expect("merkle root");
        block.header.set_merkle_root(root);
    }
    let mut sign_data = Vec::with_capacity(36);
    sign_data.extend_from_slice(&network.to_le_bytes());
    sign_data.extend_from_slice(&block.header.hash().to_bytes());
    let signature = signer.sign(&sign_data).expect("sign header");
    let mut invocation = vec![OpCode::PUSHDATA1.byte(), signature.len() as u8];
    invocation.extend_from_slice(&signature);
    let signer_key = signer.get_public_key_point().expect("signer public key");
    block.header.witness = Witness::new_with_scripts(
        invocation,
        Contract::create_multi_sig_redeem_script(1, std::slice::from_ref(&signer_key)),
    );
    block.transactions = txs;
    block
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn online_application_logs_survive_shutdown_after_acc_import() {
    verify_logs_after_reopen(false).await;
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exchange_recovery_accepts_a_legacy_index_only_with_readable_tip_logs() {
    verify_logs_after_reopen(true).await;
}

#[cfg(feature = "mdbx")]
fn recovery_index_config(root: &Path) -> crate::config::NodeConfig {
    use crate::config::{ApplicationLogsSection, NodeConfig, TokensTrackerSection};

    NodeConfig {
        application_logs: Some(ApplicationLogsSection {
            enabled: true,
            path: Some(root.join("application-logs").to_str().unwrap().to_owned()),
            ..Default::default()
        }),
        tokens_tracker: Some(TokensTrackerSection {
            enabled: true,
            db_path: Some(root.join("tokens_{0}").to_str().unwrap().to_owned()),
            enabled_trackers: vec!["NEP-11".to_owned(), "NEP-17".to_owned()],
            track_history: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[cfg(feature = "mdbx")]
fn open_recovery_tracker(
    node: &TestNode,
    root: &Path,
) -> Arc<neo_rpc_server::tokens_tracker::TokensTrackerService> {
    let tracker = crate::startup::services::maybe_enable_tokens_tracker(
        &recovery_index_config(root),
        node.system.settings(),
        &node.system,
    )
    .unwrap()
    .expect("register TokensTracker");
    // TestNode commits genesis before attaching its optional token service.
    // Mirror startup at H0. A reopened H>0 may deliberately have a gap.
    if node.system.current_block_index() == 0 {
        crate::keystore::watermark_reconcile::prepare_required_indexes(
            &node.system,
            Some(crate::config::NodeRole::Exchange),
        )
        .unwrap();
    }
    tracker
}

#[cfg(feature = "mdbx")]
fn recovery_balance_report(node: &TestNode) -> serde_json::Value {
    recovery_balance_report_for(&node.system, UInt160::zero())
}

#[cfg(feature = "mdbx")]
fn recovery_balance_report_for(system: &Arc<NeoSystem>, account: UInt160) -> serde_json::Value {
    use neo_rpc_server::{RpcHandler, RpcServer, RpcServerTokensTracker};

    let rpc = RpcServer::new(system.clone(), Default::default());
    let handlers = RpcServerTokensTracker::register_handlers();
    let query = RpcHandler::find(&handlers, "experimental_getbatchnep17balances")
        .unwrap()
        .callback();
    query(&rpc, &[serde_json::json!([account.to_string()])]).unwrap()
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exchange_recovery_preserves_ncsp_balance_seed_across_mdbx_reopens() {
    use crate::config::NodeRole;
    use crate::keystore::watermark_reconcile::check_required_indexes;
    use neo_primitives::codec::SerializableExtensions;
    use neo_rpc_server::tokens_tracker::{Nep17BalanceKey, Nep17Tracker};

    let (holder, asset) = (UInt160::from([6; 20]), UInt160::from([7; 20]));
    let rows = [(holder, asset, 777.into())];
    let mut key = vec![Nep17Tracker::rpc_prefixes().0];
    key.extend(Nep17BalanceKey::new(holder, asset).to_array().unwrap());
    for (hints, written) in [(0, 0), (2, 1)] {
        let root = tempfile::tempdir().unwrap();
        let mut node = TestNode::open(root.path());
        let mut tracker = open_recovery_tracker(&node, root.path());
        let blocks = signed_empty_chain(
            &node.validator,
            node.network,
            node.consensus,
            2,
            node.tip_hash(),
        );
        let cutoff = blocks[0].hash();
        let expected = serde_json::json!({
            "cutoff_height": 1, "cutoff_hash": cutoff.to_string(),
            "holder_hints": hints, "nep17_verified_rows": written,
        });

        // Publish the verified cutoff once. The next block must advance only
        // the checkpoint and keep the original seed visible after both opens.
        for block in blocks {
            let height = block.index();
            let tip = block.hash();
            node.system.persist_block(block).unwrap();
            if height == 1 {
                assert_eq!(
                    tracker
                        .write_verified_ncsp_cutoff_balances(
                            &rows[..written],
                            &[],
                            height,
                            cutoff,
                            hints,
                        )
                        .unwrap(),
                    written
                );
            }
            let validator = node.validator.clone();
            tracker.store().try_flush_durable().unwrap();
            node.chain_store.try_flush_durable().unwrap();
            node.logs.try_flush_durable().unwrap();
            drop(tracker);
            node.close().await;

            node = TestNode::open_with_logs_store(root.path(), validator, |store| store);
            tracker = open_recovery_tracker(&node, root.path());
            check_required_indexes(&node.system, Some(NodeRole::Exchange)).unwrap();
            let report = recovery_balance_report(&node);
            assert_eq!(report["blockindex"], height);
            assert_eq!(report["blockhash"], tip.to_string());
            assert_eq!(report["tracker_indexed_height"], height);
            assert_eq!(report["tracker_binding_verified"], true);
            assert_eq!(report["height_consistent"], true);
            assert_eq!(report["ncsp_balance_seed"], expected);
            assert_eq!(
                tracker
                    .store()
                    .try_snapshot()
                    .unwrap()
                    .has_record_bytes(&key),
                written != 0
            );
        }
        drop(tracker);
        node.close().await;
    }
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_capability_gate_survives_mdbx_reopen_and_later_complete_blocks() {
    use crate::config::NodeRole;
    use crate::keystore::watermark_reconcile::check_required_indexes;

    for (standard, history, missing) in [
        (Some("NEP-11"), true, "NEP-17 balances"),
        (Some("NEP-17"), true, "NEP-11 balances"),
        (None, false, "history"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let node = TestNode::open(root.path());
        let mut config = recovery_index_config(root.path());
        let section = config.tokens_tracker.as_mut().unwrap();
        if let Some(name) = standard {
            section.enabled_trackers = vec![name.to_owned()];
        }
        section.track_history = Some(history);
        let tracker = crate::startup::services::maybe_enable_tokens_tracker(
            &config,
            node.system.settings(),
            &node.system,
        )
        .unwrap()
        .unwrap();
        crate::keystore::watermark_reconcile::prepare_required_indexes(
            &node.system,
            Some(NodeRole::Exchange),
        )
        .unwrap();
        let acc = root.path().join("chain.0.acc");
        write_empty_archive(&acc, &node, 2);
        let imported = node.import(&acc, None, test_policy(2, 10_000)).unwrap();
        assert_eq!(imported.imported, 2);
        let next = signed_block_with_txs(
            &node.validator,
            node.network,
            node.consensus,
            3,
            node.tip_hash(),
            vec![],
        );
        let validator = node.validator.clone();
        tracker.store().try_flush_durable().unwrap();
        node.chain_store.try_flush_durable().unwrap();
        node.logs.try_flush_durable().unwrap();
        drop(tracker);
        node.close().await;

        let reopened = TestNode::open_with_logs_store(root.path(), validator, |store| store);
        let tracker = open_recovery_tracker(&reopened, root.path());
        let check = |height| {
            let cursor = tracker.try_persisted_checkpoint().unwrap().unwrap();
            assert!(cursor.verifies(reopened.network, height, reopened.tip_hash()));
            check_required_indexes(&reopened.system, None).unwrap();
            check_required_indexes(&reopened.system, Some(NodeRole::Rpc)).unwrap();
            for role in [NodeRole::Exchange, NodeRole::Archive] {
                let err = check_required_indexes(&reopened.system, Some(role)).unwrap_err();
                assert!(format!("{err:#}").contains(missing), "{err:#}");
            }
        };
        check(2);
        // A node without an indexing role may continue. Re-enabling all
        // trackers on a later block cannot reconstruct the skipped range.
        reopened.system.persist_block(next).unwrap();
        check(3);
        drop(tracker);
        reopened.close().await;
    }
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_capability_gate_marks_the_missing_prefix_on_late_activation() {
    use crate::config::NodeRole;
    use crate::keystore::watermark_reconcile::{check_required_indexes, prepare_required_indexes};
    for from_archive in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let acc = root.path().join("chain.0.acc");
        let node = TestNode::open(root.path());
        let validator = node.validator.clone();
        write_empty_archive(&acc, &node, 4);
        let first = node.import(&acc, Some(2), test_policy(2, 10_000)).unwrap();
        assert_eq!(first.final_height, 2);
        node.close().await;
        let late = TestNode::open_with_logs_store(root.path(), validator.clone(), |store| store);
        let tracker = open_recovery_tracker(&late, root.path());
        assert!(prepare_required_indexes(&late.system, Some(NodeRole::Exchange)).is_err());
        prepare_required_indexes(&late.system, Some(NodeRole::Rpc)).unwrap();
        assert_eq!(tracker.try_persisted_height().unwrap(), None);
        if from_archive {
            let tail = late.import(&acc, None, test_policy(2, 10_000)).unwrap();
            assert_eq!(tail.imported, 2);
        } else {
            for height in 3..=4 {
                let block = signed_empty_block(
                    &validator,
                    late.network,
                    late.consensus,
                    height,
                    late.tip_hash(),
                );
                late.system.persist_block(block).unwrap();
            }
        }
        tracker.store().try_flush_durable().unwrap();
        drop(tracker);
        late.close().await;
        let reopened = TestNode::open_with_logs_store(root.path(), validator, |store| store);
        let tracker = open_recovery_tracker(&reopened, root.path());
        let report = recovery_balance_report(&reopened);
        assert_eq!(report["height_consistent"], true);
        assert_eq!(report["tracker_binding_verified"], true);
        assert_eq!(report["nep17_balance_gap"]["height"], 2, "{report}");
        assert_eq!(report["accounts"][0]["balances_complete"], false);
        for role in [NodeRole::Exchange, NodeRole::Archive] {
            let err = check_required_indexes(&reopened.system, Some(role)).unwrap_err();
            assert!(
                format!("{err:#}").contains("NEP-17 balances at height 2"),
                "{err:#}"
            );
        }
        drop(tracker);
        reopened.close().await;
    }
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_capability_gate_finds_an_unindexed_block_before_a_resumed_acc_batch() {
    use crate::config::NodeRole;
    use crate::keystore::watermark_reconcile::check_required_indexes;

    let root = tempfile::tempdir().unwrap();
    let acc = root.path().join("chain.0.acc");
    let node = TestNode::open(root.path());
    let validator = node.validator.clone();
    write_empty_archive(&acc, &node, 4);
    let tracker = open_recovery_tracker(&node, root.path());
    let first = node.import(&acc, Some(1), test_policy(2, 10_000)).unwrap();
    assert_eq!(first.final_height, 1);
    check_required_indexes(&node.system, Some(NodeRole::Exchange)).unwrap();
    tracker.store().try_flush_durable().unwrap();
    drop(tracker);
    node.close().await;

    // An ordinary node advances only the ledger and logs at height 2.
    let resumed = TestNode::open_with_logs_store(root.path(), validator.clone(), |store| store);
    let gap = resumed
        .import(&acc, Some(2), test_policy(2, 10_000))
        .unwrap();
    assert_eq!(gap.final_height, 2);
    let tracker = open_recovery_tracker(&resumed, root.path());
    assert_eq!(tracker.try_persisted_height().unwrap(), Some(1));
    let tail = resumed.import(&acc, None, test_policy(2, 10_000)).unwrap();
    assert_eq!(tail.imported, 2);
    assert_eq!(tail.final_height, 4);
    tracker.store().try_flush_durable().unwrap();
    drop(tracker);
    resumed.close().await;

    let reopened = TestNode::open_with_logs_store(root.path(), validator, |store| store);
    let tracker = open_recovery_tracker(&reopened, root.path());
    let cursor = tracker.try_persisted_checkpoint().unwrap().unwrap();
    assert!(cursor.verifies(reopened.network, 4, reopened.tip_hash()));
    check_required_indexes(&reopened.system, None).unwrap();
    for role in [NodeRole::Exchange, NodeRole::Archive] {
        let err = check_required_indexes(&reopened.system, Some(role)).unwrap_err();
        assert!(format!("{err:#}").contains("NEP-17 balances"), "{err:#}");
    }
    // The missing height is 2. Neither newly indexed member of 3..=4 was skipped.
    let mut expected = reopened.network.to_be_bytes().to_vec();
    expected.extend(3_u64.to_be_bytes().repeat(4));
    assert_eq!(
        tracker
            .store()
            .try_snapshot()
            .unwrap()
            .try_get_bytes(b"\xfeTCAP\x01"),
        Some(expected)
    );
    drop(tracker);
    reopened.close().await;
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exchange_recovery_rejects_foreign_tokens_at_the_same_height() {
    use crate::config::NodeRole;
    use crate::keystore::watermark_reconcile::check_required_indexes;

    let index_dir = tempfile::tempdir().unwrap();
    let original = TestNode::open(index_dir.path());
    let tracker = open_recovery_tracker(&original, index_dir.path());
    let import = |node: &TestNode, dir: &Path| {
        let archive = dir.join("chain.0.acc");
        write_empty_archive(&archive, node, 2);
        assert_eq!(
            node.import(&archive, None, test_policy(2, 10_000))
                .unwrap()
                .imported,
            2
        );
        node.tip_hash()
    };
    let original_tip = import(&original, index_dir.path());
    check_required_indexes(&original.system, Some(NodeRole::Exchange)).unwrap();
    tracker.store().try_flush_durable().unwrap();
    drop(tracker);
    original.close().await;

    // A second isolated chain has its own logs and a different committee.
    // Opening the first chain's complete tracker store reproduces a mixed backup.
    let second_dir = tempfile::tempdir().unwrap();
    let second = TestNode::open(second_dir.path());
    assert_ne!(import(&second, second_dir.path()), original_tip);
    let tracker = open_recovery_tracker(&second, index_dir.path());
    assert_eq!(tracker.try_persisted_height().unwrap(), Some(2));
    for role in [NodeRole::Archive, NodeRole::Exchange] {
        let error = check_required_indexes(&second.system, Some(role)).unwrap_err();
        assert!(format!("{error:#}").contains("TokensTracker"), "{error:#}");
    }
    check_required_indexes(&second.system, None).unwrap();
    drop(tracker);
    second.close().await;
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exchange_recovery_retries_after_a_rejected_token_row_and_mdbx_reopen() {
    use crate::config::NodeRole;
    use crate::keystore::watermark_reconcile::check_required_indexes;
    use neo_primitives::codec::{
        BinaryWriter, IoError, IoResult, MemoryReader, SerializableExtensions,
    };
    use neo_rpc_server::tokens_tracker::{
        Nep17BalanceKey, Nep17Tracker, TokenBalance, TrackerBase,
    };

    // Fail before the second row reaches the backend. The underlying MDBX
    // transaction would still accept the previous row and a new checkpoint.
    struct RejectedRow;
    impl Serializable for RejectedRow {
        fn serialize(&self, _: &mut BinaryWriter) -> IoResult<()> {
            Err(IoError::invalid_data("test token row rejected"))
        }
        fn deserialize(_: &mut MemoryReader) -> IoResult<Self> {
            Err(IoError::invalid_data("test token row rejected"))
        }
        fn size(&self) -> usize {
            1
        }
    }
    let root = tempfile::tempdir().unwrap();
    let node = TestNode::open(root.path());
    let service = open_recovery_tracker(&node, root.path());
    let blocks = signed_empty_chain(
        &node.validator,
        node.network,
        node.consensus,
        2,
        node.tip_hash(),
    );
    node.system.persist_block(blocks[0].clone()).unwrap();
    let key = Nep17BalanceKey::new(UInt160::from([6; 20]), UInt160::from([7; 20]));
    let prefix = Nep17Tracker::rpc_prefixes().0;
    let mut raw_key = vec![prefix];
    raw_key.extend(key.to_array().unwrap());
    {
        let mut batch = TrackerBase::new(service.store(), 100, true, node.system.clone());
        batch.reset_batch();
        batch.begin_block(&blocks[1]);
        batch
            .put(
                prefix,
                &key,
                &TokenBalance {
                    balance: 42.into(),
                    last_updated_block: 2,
                },
            )
            .unwrap();
        assert!(batch.put(prefix, &key, &RejectedRow).is_err());
        assert!(batch.commit().is_err());
    }
    service.store().try_flush_durable().unwrap();
    node.chain_store.try_flush_durable().unwrap();
    node.logs.try_flush_durable().unwrap();
    let validator = node.validator.clone();
    drop(service);
    node.close().await;

    let resumed = TestNode::open_with_logs_store(root.path(), validator, |store| store);
    let service = open_recovery_tracker(&resumed, root.path());
    check_required_indexes(&resumed.system, Some(NodeRole::Exchange)).unwrap();
    let cursor = || service.try_persisted_checkpoint().unwrap().unwrap();
    assert!(cursor().verifies(resumed.network, 1, blocks[0].hash()));
    assert!(
        !service
            .store()
            .try_snapshot()
            .unwrap()
            .has_record_bytes(&raw_key)
    );
    resumed.system.persist_block(blocks[1].clone()).unwrap();
    assert!(cursor().verifies(resumed.network, 2, blocks[1].hash()));
    check_required_indexes(&resumed.system, Some(NodeRole::Archive)).unwrap();
    drop(service);
    resumed.close().await;
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_acc_requires_the_final_tracker_commit_and_preserves_prior_errors() {
    for (bad_tail, conflict) in [(false, true), (true, true), (true, false)] {
        let root = tempfile::tempdir().unwrap();
        let node = TestNode::open(root.path());
        let service = open_recovery_tracker(&node, root.path());
        // The final tracker transaction must reject an existing conflicting
        // checkpoint. Its store still supports normal reads and durable flushes.
        let other = hash_of(0xab);
        if conflict {
            service
                .commit_external_deltas_with_tip(Default::default(), 1, Some(other))
                .unwrap();
        }
        let mut blocks = signed_empty_chain(
            &node.validator,
            node.network,
            node.consensus,
            2,
            node.tip_hash(),
        );
        let archive = root.path().join("chain.0.acc");
        if bad_tail {
            blocks[1].header.set_prev_hash(hash_of(0xee));
        }
        write_archive(&archive, 1, &blocks[..if bad_tail { 2 } else { 1 }]);
        let result = node.import(&archive, None, test_policy(0, 10_000));
        assert!(!node.system.context().is_fast_sync_mode());
        assert_eq!(service.error_count(), u64::from(conflict));
        assert_eq!(node.tip_hash(), blocks[0].hash());
        assert_eq!(node.logs.watermark(), Some((1, blocks[0].hash())));
        assert!(!node.logs.import_session_active());
        // A malformed successor rejected before execution does not invalidate
        // the pending, already accepted first block.
        let cursor = service.try_persisted_checkpoint().unwrap().unwrap();
        assert!(cursor.verifies(
            node.network,
            1,
            if conflict { other } else { blocks[0].hash() }
        ));
        let error = result.expect_err("the archive or token index failed");
        let message = format!("{error:#}");
        if bad_tail {
            assert!(message.contains("does not extend"), "{message}");
        } else {
            assert!(message.contains("token-tracker"), "{message}");
        }
        drop(service);
        node.close().await;
    }
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_acc_never_publishes_token_rows_for_an_aborted_block() {
    use neo_execution::ledger::ApplicationExecuted;
    use neo_storage::persistence::PersistenceDataCache;
    use neo_system::events::handlers::CoreResult;

    struct RejectSecond;
    impl CommittingHandler for RejectSecond {
        fn run_during_fast_sync(&self) -> bool {
            true
        }
        fn blockchain_committing_handler(
            &self,
            _: Option<&NeoSystem>,
            _: &Block,
            _: &PersistenceDataCache,
            _: &[ApplicationExecuted],
        ) {
        }
        fn try_blockchain_committing_handler(
            &self,
            _: Option<&NeoSystem>,
            block: &Block,
            _: &PersistenceDataCache,
            _: &[ApplicationExecuted],
        ) -> CoreResult<()> {
            if block.index() == 2 {
                return Err("reject block two after indexing".into());
            }
            Ok(())
        }
    }

    for interval in [1, 10_000] {
        let root = tempfile::tempdir().unwrap();
        let node = TestNode::open(root.path());
        let service = open_recovery_tracker(&node, root.path());
        node.system
            .register_committing_handler(Arc::new(RejectSecond))
            .unwrap();
        let genesis = node.tip_hash();
        service
            .commit_external_deltas_with_tip(Default::default(), 0, Some(genesis))
            .unwrap();
        let blocks = signed_empty_chain(&node.validator, node.network, node.consensus, 2, genesis);
        let archive = root.path().join("chain.0.acc");
        write_archive(&archive, 1, &blocks);
        let error = node
            .import(&archive, None, test_policy(0, interval))
            .expect_err("reject block two");
        assert!(!node.system.context().is_fast_sync_mode());
        assert!(node.logs.get_block_log(&blocks[1].hash()).is_none());
        assert!(
            format!("{error:#}").contains("reject block two after indexing"),
            "{error:#}"
        );
        let accepted = blocks[0].hash();
        assert_eq!(node.tip_hash(), accepted);
        assert_eq!(node.logs.watermark(), Some((1, accepted)));
        assert!(!node.logs.import_session_active());
        let cursor = service.try_persisted_checkpoint().unwrap().unwrap();
        let (height, hash) = if interval == 1 {
            (1, accepted)
        } else {
            (0, genesis)
        };
        assert!(cursor.verifies(node.network, height, hash), "{cursor:?}");
        drop(service);
        node.close().await;
    }
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exchange_recovery_seeds_unindexed_genesis_balances_before_live_blocks() {
    use crate::config::NodeRole;
    use crate::keystore::watermark_reconcile::check_required_indexes;
    use crate::startup::services::{maybe_enable_application_logs, maybe_enable_tokens_tracker};
    use neo_execution::native::{GasToken, NeoToken};

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("chain");
    let validator = KeyPair::generate().unwrap();
    let mut settings = neo_protocol::ProtocolSettings::testnet();
    settings.standby_committee = vec![validator.get_public_key_point().unwrap()];
    settings.validators_count = 1;
    let account = Contract::create_multi_sig_contract(1, &settings.standby_committee).script_hash();
    let open = || {
        let provider = MdbxStoreProvider::from_storage_config(StorageConfig {
            path: path.clone(),
            ..Default::default()
        });
        NeoSystem::new_with_state_service_deferring_genesis(
            settings.clone(),
            Some(Arc::new(provider)),
            Some(path.to_str().unwrap().to_owned()),
            None,
        )
        .unwrap()
    };
    // The old node persisted only the chain, with neither index attached.
    let old = open();
    old.persist_genesis_if_absent().unwrap();
    old.store().try_flush_durable().unwrap();
    old.shutdown().await.unwrap();

    let mut config = recovery_index_config(root.path());
    config.role = Some(NodeRole::Exchange);
    let attach = |system: &Arc<NeoSystem>| {
        maybe_enable_application_logs(&config, &settings, system)
            .unwrap()
            .unwrap();
        maybe_enable_tokens_tracker(&config, &settings, system)
            .unwrap()
            .unwrap()
    };
    let upgraded = open();
    let tracker = attach(&upgraded);
    crate::keystore::watermark_reconcile::prepare_required_indexes(&upgraded, config.role).unwrap();
    upgraded.persist_genesis_if_absent().unwrap();
    tracker.store().try_flush_durable().unwrap();
    drop(tracker);
    upgraded.shutdown().await.unwrap();

    let reopened = open();
    let tracker = attach(&reopened);
    // Check disk before another startup check could repair an in-memory-only seed.
    assert_eq!(tracker.try_persisted_height().unwrap(), Some(0));
    for height in [0, 1] {
        if height == 1 {
            let block = signed_empty_block(
                &validator,
                settings.network,
                account,
                1,
                reopened.genesis_block().hash(),
            );
            reopened.persist_block(block).unwrap();
        }
        let report = recovery_balance_report_for(&reopened, account);
        assert_eq!(report["blockindex"], height);
        assert_eq!(report["height_consistent"], true);
        assert_eq!(report["nep17_balance_gap"], serde_json::Value::Null);
        assert_eq!(report["tracker_binding_verified"], true);
        let entry = &report["accounts"][0];
        assert_eq!(entry["balances_complete"], true, "{report}");
        let rows = entry["balance"].as_array().unwrap();
        let snapshot = reopened.try_read_snapshot().unwrap();
        let neo = NeoToken::new()
            .balance_of_snapshot(&snapshot, &account)
            .unwrap();
        let gas = GasToken::new()
            .balance_of_snapshot(&snapshot, &account)
            .unwrap();
        assert_eq!(neo, NeoToken::new().total_supply());
        assert_eq!(rows.len(), 2, "{report}");
        for (asset, amount) in [
            (NeoToken::contract_hash(), neo),
            (GasToken::contract_hash(), gas),
        ] {
            let row = rows
                .iter()
                .find(|r| r["assethash"] == asset.to_string())
                .unwrap();
            assert_eq!(row["amount"], amount.to_string());
        }
    }
    check_required_indexes(&reopened, config.role).unwrap();
    drop(tracker);
    reopened.shutdown().await.unwrap();
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exchange_recovery_keeps_old_indexes_intact_before_genesis() {
    use crate::config::NodeRole;
    use crate::keystore::watermark_reconcile::{check_required_indexes, prepare_required_indexes};
    use crate::startup::services::{maybe_enable_application_logs, maybe_enable_tokens_tracker};

    let root = tempfile::tempdir().unwrap();
    let config = recovery_index_config(root.path());
    let old = TestNode::open(root.path());
    let settings = old.system.settings().clone();
    let tokens = maybe_enable_tokens_tracker(&config, &settings, &old.system)
        .unwrap()
        .unwrap();
    crate::keystore::watermark_reconcile::prepare_required_indexes(
        &old.system,
        Some(NodeRole::Exchange),
    )
    .unwrap();
    let block = signed_empty_block(
        &old.validator,
        old.network,
        old.consensus,
        1,
        old.tip_hash(),
    );
    let previous = block.hash();
    old.system.persist_block(block).unwrap();
    old.logs.try_flush_durable().unwrap();
    tokens.store().try_flush_durable().unwrap();
    check_required_indexes(&old.system, Some(NodeRole::Exchange)).unwrap();
    drop(tokens);
    old.close().await;

    // A newly selected ledger path must not reset either preexisting store.
    // Repeat with an existing H0 ledger and with each store reused separately.
    for (case, existing_genesis, old_logs, old_tokens) in [
        ("both", false, true, true),
        ("logs", false, true, false),
        ("tokens", false, false, true),
        ("new", false, false, false),
        ("h0-logs", true, true, false),
        ("h0-tokens", true, false, true),
        ("h0-unbound", true, false, false),
        ("h0-new", true, false, false),
    ] {
        let dir = root.path().join(case);
        let path = dir.join("fresh-chain");
        let provider = MdbxStoreProvider::from_storage_config(StorageConfig {
            path: path.clone(),
            ..Default::default()
        });
        let fresh = NeoSystem::new_with_state_service_deferring_genesis(
            settings.clone(),
            Some(Arc::new(provider)),
            Some(path.to_str().unwrap().to_owned()),
            None,
        )
        .unwrap();
        if existing_genesis {
            fresh.persist_genesis_if_absent().unwrap();
        }
        let mut selected = recovery_index_config(&dir);
        if old_logs {
            selected.application_logs = config.application_logs.clone();
        }
        if old_tokens {
            selected.tokens_tracker = config.tokens_tracker.clone();
        }
        let logs = maybe_enable_application_logs(&selected, &settings, &fresh)
            .unwrap()
            .unwrap();
        let tokens = maybe_enable_tokens_tracker(&selected, &settings, &fresh)
            .unwrap()
            .unwrap();
        let genesis = fresh.genesis_block().hash();
        for role in [None, Some(NodeRole::Dev), Some(NodeRole::Rpc)] {
            check_required_indexes(&fresh, role).unwrap();
        }
        if case == "h0-unbound" {
            // A nonempty pre-cursor index is not a fresh database. Verify
            // both stores before publishing even the first recovered row.
            let db = tokens.store();
            let mut view = db.try_snapshot().unwrap();
            let writer = Arc::get_mut(&mut view).unwrap();
            writer.put(vec![0xe8, 7], vec![5]).unwrap();
            writer.try_commit().unwrap();
            drop(view);
            let err = prepare_required_indexes(&fresh, Some(NodeRole::Exchange)).unwrap_err();
            assert!(format!("{err:#}").contains("nonempty TokensTracker"));
            assert!(logs.get_block_log(&genesis).is_none());
            assert_eq!(logs.watermark(), None);
            assert_eq!(tokens.try_persisted_height().unwrap(), None);
            assert_eq!(
                db.try_snapshot().unwrap().try_get_bytes(&[0xe8, 7]),
                Some(vec![5])
            );
        } else if old_logs || old_tokens {
            let name = if old_logs {
                "ApplicationLogs"
            } else {
                "TokensTracker"
            };
            for role in [NodeRole::Exchange, NodeRole::Archive] {
                let err = prepare_required_indexes(&fresh, Some(role)).unwrap_err();
                assert!(format!("{err:#}").contains(name), "{case} {err:#}");
            }
            let ledger = neo_execution::LedgerContract::new();
            assert_eq!(
                ledger.contains_block(&fresh.try_read_snapshot().unwrap(), &genesis),
                existing_genesis
            );
            assert_eq!(logs.watermark(), old_logs.then_some((1, previous)));
            assert_eq!(logs.get_block_log(&previous).is_some(), old_logs);
            assert_eq!(
                tokens.try_persisted_height().unwrap(),
                old_tokens.then_some(1)
            );
        } else {
            prepare_required_indexes(&fresh, Some(NodeRole::Exchange)).unwrap();
            fresh.persist_genesis_if_absent().unwrap();
            logs.flush();
            let log = logs
                .get_block_log(&genesis)
                .expect("indexed genesis receipt");
            prepare_required_indexes(&fresh, Some(NodeRole::Archive)).unwrap();
            assert_eq!(logs.get_block_log(&genesis), Some(log));
            assert_eq!(logs.watermark(), Some((0, genesis)));
            assert!(tokens.try_required_checkpoint().unwrap().unwrap().verifies(
                settings.network,
                0,
                genesis
            ));
        }
        fresh.shutdown().await.unwrap();
    }
}

#[cfg(feature = "mdbx")]
async fn verify_logs_after_reopen(legacy: bool) {
    use crate::config::NodeRole;
    use crate::keystore::watermark_reconcile::check_required_indexes;

    let omit_record = |store: &Arc<dyn Store>, key: Vec<u8>| {
        let mut view = store.try_snapshot().unwrap();
        let writer = Arc::get_mut(&mut view).unwrap();
        writer.delete(key).unwrap();
        writer.try_commit().unwrap();
        store.try_flush_durable().unwrap();
    };
    let root = tempfile::tempdir().expect("temporary directory");
    let node = TestNode::open(root.path());
    let tokens = open_recovery_tracker(&node, root.path());
    let acc = root.path().join("chain.0.acc");
    write_empty_archive(&acc, &node, 2);
    let summary = node
        .import(&acc, None, test_policy(2, 10_000))
        .expect("import");
    assert_eq!(summary.imported, 2);
    let imported = node.tip_hash();
    assert!(!node.logs.import_session_active());
    assert_eq!(node.logs.watermark(), Some((2, imported)));
    assert!(
        tokens
            .try_persisted_checkpoint()
            .unwrap()
            .unwrap()
            .verifies(node.network, 2, imported)
    );
    check_required_indexes(&node.system, Some(NodeRole::Exchange)).unwrap();

    // Continue in the same process, as when --import-only is omitted.
    let tx = signed_consensus_tx(&node.validator, node.network, node.consensus, 3, 100);
    let tx_hash = tx.hash();
    let block = signed_block_with_txs(
        &node.validator,
        node.network,
        node.consensus,
        3,
        imported,
        vec![tx],
    );
    let online = block.hash();
    node.system
        .verify_imported_block(None, &block, None)
        .expect("verify online block");
    node.system
        .persist_block(block)
        .expect("persist online block");
    assert_eq!(node.tip_hash(), online);
    assert_eq!(node.logs.last_indexed_height(), Some(3));
    let receipt = node
        .logs
        .get_transaction_log(&tx_hash)
        .expect("transaction log");
    assert_eq!(receipt["txid"], tx_hash.to_string());
    assert_eq!(receipt["executions"][0]["vmstate"], "HALT");

    // Production shuts down the actors, then flushes the chain and log stores.
    let validator = node.validator.clone();
    {
        let chain = Arc::clone(&node.chain_store);
        let logs = Arc::clone(&node.logs);
        let store = Arc::clone(&node.logs_store);
        node.close().await;
        chain.try_flush_durable().expect("flush chain");
        logs.flush();
        tokens.flush();
        if legacy {
            // A pre-binding token index only persisted the four-byte height.
            omit_record(&tokens.store(), vec![0xfd]);
        }
        drop(tokens);
        if legacy {
            // Pre-cursor indexes without retention only had block and tx keys.
            omit_record(&store, vec![0x43]);
        }
    }

    let reopened = TestNode::open_with_logs_store(root.path(), validator, |store| store);
    let tokens = open_recovery_tracker(&reopened, root.path());
    for role in [NodeRole::Exchange, NodeRole::Archive] {
        check_required_indexes(&reopened.system, Some(role)).unwrap();
    }
    assert_eq!(reopened.system.current_block_index(), 3);
    assert_eq!(reopened.tip_hash(), online);
    let cursor = tokens.try_persisted_checkpoint().unwrap().unwrap();
    assert_eq!(cursor.height, 3);
    assert_eq!(
        cursor.binding,
        (!legacy).then_some((reopened.network, online))
    );
    let report = recovery_balance_report(&reopened);
    assert_eq!(report["height_consistent"], true);
    assert_eq!(report["tracker_binding_verified"], !legacy);
    assert_eq!(
        report.get("ncsp_balance_seed"),
        Some(&serde_json::Value::Null)
    );
    drop(tokens);
    assert_eq!(reopened.logs.last_indexed_height(), (!legacy).then_some(3));
    assert_eq!(reopened.logs.watermark(), (!legacy).then_some((3, online)));
    assert!(reopened.logs.get_block_log(&imported).is_some());
    assert!(reopened.logs.get_block_log(&online).is_some());
    assert_eq!(reopened.logs.get_transaction_log(&tx_hash), Some(receipt));
    // A tip cursor or readable block on its own does not prove a tx is indexed.
    let mut key = vec![0x41];
    key.extend_from_slice(tx_hash.as_byte_slice());
    omit_record(&reopened.logs_store, key);
    let err = check_required_indexes(&reopened.system, Some(NodeRole::Exchange)).unwrap_err();
    assert!(format!("{err:#}").contains(&tx_hash.to_string()), "{err:#}");
    reopened.close().await;
}

/// A batched run must reject a later-block transaction that expires at the
/// height reached by an earlier block of the same run. Verifying every block
/// against the pre-batch tip would accept it.
#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn a_batched_chunk_rejects_a_transaction_that_expires_at_the_later_height() {
    let root = tempfile::tempdir().expect("temporary directory");
    let node = TestNode::open(root.path());
    let block1 = signed_empty_block(
        &node.validator,
        node.network,
        node.consensus,
        1,
        node.tip_hash(),
    );
    let expired = signed_consensus_tx(&node.validator, node.network, node.consensus, 2, 1);
    let block2 = signed_block_with_txs(
        &node.validator,
        node.network,
        node.consensus,
        2,
        block1.hash(),
        vec![expired],
    );
    let acc = root.path().join("chain.0.acc");
    write_archive(&acc, 1, &[block1, block2]);
    let error = node
        .import(&acc, None, test_policy(4, 10_000))
        .expect_err("a transaction that expires at height 2 must fail batched import");
    let height = node.system.current_block_index();
    let poisoned = node.system.is_persistence_poisoned();
    node.close().await;

    let message = format!("{error:#}");
    assert!(
        message.contains("imported block 2 failed transaction verification"),
        "unexpected error: {message}"
    );
    assert_eq!(
        height, 0,
        "the expired later-block transaction must leave the batched import at genesis"
    );
    assert!(
        !poisoned,
        "a rejected archive record must not poison the system"
    );
}

/// The same transaction hash in two consecutive blocks of one batched run must
/// fail: after the first block the hash is already on chain.
#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn a_batched_chunk_rejects_the_same_transaction_in_two_consecutive_blocks() {
    let root = tempfile::tempdir().expect("temporary directory");
    let node = TestNode::open(root.path());
    let tx = signed_consensus_tx(&node.validator, node.network, node.consensus, 1, 100);
    let block1 = signed_block_with_txs(
        &node.validator,
        node.network,
        node.consensus,
        1,
        node.tip_hash(),
        vec![tx.clone()],
    );
    let block2 = signed_block_with_txs(
        &node.validator,
        node.network,
        node.consensus,
        2,
        block1.hash(),
        vec![tx],
    );
    let acc = root.path().join("chain.0.acc");
    write_archive(&acc, 1, &[block1, block2]);
    let error = node
        .import(&acc, None, test_policy(4, 10_000))
        .expect_err("a duplicate transaction hash in the next block of the run must fail");
    let height = node.system.current_block_index();
    let poisoned = node.system.is_persistence_poisoned();
    node.close().await;

    let message = format!("{error:#}");
    assert!(
        message.contains("imported block 2 failed transaction verification"),
        "unexpected error: {message}"
    );
    assert_eq!(
        height, 0,
        "the duplicate transaction must leave the batched import at genesis"
    );
    assert!(
        !poisoned,
        "a rejected archive record must not poison the system"
    );
}

/// Version-1 batched ACC import must resolve `prev_prev` from earlier headers
/// of the same unpersisted run. After a mid-run `NextConsensus` change the
/// following header has to carry the new committee script; missing `prev_prev`
/// from the committed store would reject that valid archive.
#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn batched_v1_import_resolves_prev_prev_inside_unpersisted_run() {
    let root = tempfile::tempdir().expect("temporary directory");
    let node = TestNode::open(root.path());
    let validator_b = KeyPair::generate().expect("second validator");
    let validator_b_key = validator_b
        .get_public_key_point()
        .expect("second validator public key");
    let consensus_b =
        Contract::create_multi_sig_contract(1, std::slice::from_ref(&validator_b_key))
            .script_hash();

    // Genesis is v0 and names committee A. H1 is the first v1 header and must
    // carry A's script. H2 keeps the same committee on the wire for H2's
    // witness (A) but announces B, so H3 needs prev_prev = H1 to see the
    // NextConsensus change and must carry B's script. H4 omits the script.
    // H5 omits it too and has to walk back through scriptless H4 to H3.
    let h1 = signed_v1_empty_block(
        &node.validator,
        node.network,
        node.consensus,
        node.consensus,
        1,
        node.tip_hash(),
        true,
    );
    let h2 = signed_v1_empty_block(
        &node.validator,
        node.network,
        node.consensus,
        consensus_b,
        2,
        h1.hash(),
        false,
    );
    let h3 = signed_v1_empty_block(
        &validator_b,
        node.network,
        consensus_b,
        consensus_b,
        3,
        h2.hash(),
        true,
    );
    let h4 = signed_v1_empty_block(
        &validator_b,
        node.network,
        consensus_b,
        consensus_b,
        4,
        h3.hash(),
        false,
    );
    let h5 = signed_v1_empty_block(
        &validator_b,
        node.network,
        consensus_b,
        consensus_b,
        5,
        h4.hash(),
        false,
    );

    let acc = root.path().join("chain.0.acc");
    write_archive(&acc, 1, &[h1, h2, h3, h4, h5]);
    let summary = node
        .import(&acc, None, test_policy(8, 10_000))
        .expect("valid v1 archive with a mid-run NextConsensus change must import");
    let height = node.system.current_block_index();
    node.close().await;

    assert_eq!(summary.imported, 5);
    assert_eq!(height, 5);
    assert_eq!(summary.counters.empty_block_batches, 1);
}
