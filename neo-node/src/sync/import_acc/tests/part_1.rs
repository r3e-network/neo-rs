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

/// A batched run must reject a later-block transaction that expires at the
/// height reached by an earlier block of the same run. Verifying every block
/// against the pre-batch tip would accept it.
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
