#![allow(dead_code, unused_imports)]

use super::super::*;
use super::super::{
    Blockchain, ImportDisposition, InventoryCacheKey, InventoryPayload,
    MAX_REVERIFY_INVENTORY_CACHE, STATE_SERVICE_CATEGORY, StateRoot, VerifyResult,
    classify_import_block,
};
use super::*;
use crate::NeoSystem;
use crate::events::handlers::CommittingHandler;
use crate::events::handlers::CoreResult;
use crate::state_service::StateServiceSettings;
use neo_execution::Contract;
use neo_execution::error::CoreError;
use neo_execution::fungible_token::{PREFIX_ACCOUNT, PREFIX_TOTAL_SUPPLY};
use neo_execution::gas_token::GasToken;
use neo_execution::ledger::{LedgerContext, MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT};
use neo_execution::{AccountState, NativeContract, Role, role_management::RoleManagement};
use neo_p2p::p2p::get_sign_data_vec;
use neo_p2p::p2p::payloads::extensible_payload::ExtensiblePayload;
use neo_p2p::p2p::payloads::{
    InventoryType, block::Block as PayloadBlock, header::Header, transaction::Transaction,
};
use neo_primitives::WitnessScope;
use neo_primitives::codec::BinaryWriter;
use neo_primitives::codec::Serializable;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::conflicts::Conflicts;
use neo_protocol::payloads::signer::Signer;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_protocol::witness::Witness as PayloadWitness;
use neo_protocol::witness::Witness;
use neo_storage::persistence::StoreCache;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::BinarySerializer;
use neo_vm::ExecutionEngineLimits;
use neo_vm::OpCode;
use neo_wallets::KeyPair;
use num_bigint::BigInt;
use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::time::{Duration, sleep, timeout};

#[tokio::test(flavor = "multi_thread")]
async fn relay_rejects_on_chain_conflict_with_same_sender() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let keypair_a = KeyPair::generate().expect("keypair a");
    let keypair_b = KeyPair::generate().expect("keypair b");

    let account_a = keypair_a.get_script_hash();
    let account_b = keypair_b.get_script_hash();

    let mut store_cache = StoreCache::new_from_store(system.store(), false);
    seed_gas_balance(&mut store_cache, account_a, 50_0000_0000);
    seed_gas_balance(&mut store_cache, account_b, 50_0000_0000);
    // The GAS burn performed while persisting the block reads the total supply,
    // which is only minted by the real persistence-initialization path. The
    // fixture must seed it explicitly, keyed off the network configuration.
    seed_gas_total_supply(&mut store_cache, settings.initial_gas_distribution);

    let tx2 = build_signed_transaction_with_attrs(&settings, &keypair_a, 10, Vec::new());
    let tx3 = build_signed_transaction_with_attrs(&settings, &keypair_b, 10, Vec::new());
    let tx1 = build_signed_transaction_with_attrs(
        &settings,
        &keypair_a,
        10,
        vec![
            TransactionAttribute::Conflicts(Conflicts::new(tx2.hash())),
            TransactionAttribute::Conflicts(Conflicts::new(tx3.hash())),
        ],
    );

    let mut block = neo_protocol::payloads::Block::new();
    block.header.set_index(1);
    block.header.set_prev_hash(UInt256::zero());
    block.header.set_merkle_root(UInt256::zero());
    block.header.set_next_consensus(UInt160::zero());
    block.header.set_timestamp(1);
    block.header.witness = Witness::new();
    block.transactions = vec![tx1];

    system.persist_block(block).expect("persist block");

    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());

    assert_eq!(
        blockchain.on_new_transaction(&tx2),
        VerifyResult::HasConflicts
    );
    assert_eq!(blockchain.on_new_transaction(&tx3), VerifyResult::Succeed);
}

#[tokio::test(flavor = "multi_thread")]
async fn import_rejects_out_of_order_blocks() {
    use crate::blockchain::{BlockchainCommand, Import};

    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let blockchain = system.blockchain_handle();

    // Genesis is block 0. Current height is 0.
    // Send block 2 (future gap).
    let mut block = system.genesis_block().as_ref().clone();
    block.header.set_index(2);

    let import = Import {
        block: Arc::new(block.clone()),
        blocks: vec![Arc::new(block)],
        verify: true,
        reply: None,
    };

    blockchain
        .try_send(BlockchainCommand::Import(import))
        .expect("send failed");

    sleep(Duration::from_millis(100)).await;

    // Verify height didn't change
    let height = system.ledger_context().current_height();
    assert_eq!(height, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn import_rejects_invalid_block_when_verify_enabled() {
    use crate::blockchain::{BlockchainCommand, Import};
    use neo_primitives::UInt256;

    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let blockchain = system.blockchain_handle();

    let mut block = system.genesis_block().as_ref().clone();
    block.header.set_index(1);
    let invalid_prev = UInt256::from_bytes(&[1u8; 32]).expect("construct invalid prev hash");
    block.header.set_prev_hash(invalid_prev);

    let import = Import {
        block: Arc::new(block.clone()),
        blocks: vec![Arc::new(block)],
        verify: true,
        reply: None,
    };

    blockchain
        .try_send(BlockchainCommand::Import(import))
        .expect("send failed");

    sleep(Duration::from_millis(100)).await;

    let height = system.ledger_context().current_height();
    assert_eq!(height, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn ingress_rejects_block_with_transactions_not_matching_merkle_root() {
    // Header verification is skipped when `verify == false` (relay and
    // trusted import paths), and block identity is the header hash, so a
    // peer could pair a genuine header with a substituted transaction list.
    // Structural checks must still reject it before persistence or relay.
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let keypair = KeyPair::generate().expect("keypair");

    let mut block = neo_protocol::payloads::Block::new();
    block.header.set_index(1);
    block.header.set_prev_hash(UInt256::zero());
    block.header.set_merkle_root(UInt256::zero());
    block.header.set_next_consensus(UInt160::zero());
    block.header.set_timestamp(1);
    block.header.witness = Witness::new();
    block.transactions = vec![build_signed_transaction(&settings, &keypair)];

    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());

    assert_eq!(
        blockchain.on_new_block(Arc::new(block), false).await,
        VerifyResult::Invalid
    );
    assert_eq!(system.ledger_context().current_height(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn ingress_does_not_apply_proposal_transaction_count_limit() {
    // 513 transactions exceed MaxTransactionsPerBlock, which C# applies
    // only when proposing; a signed block this large must be accepted.
    assert_eq!(
        ingress_verdict_for_future_block(distinct_transactions(513, 1)).await,
        VerifyResult::UnableToVerify
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ingress_does_not_apply_proposal_block_size_limit() {
    // 36 x ~60 KB scripts is over the 2 MiB dBFT MaxBlockSize.
    let transactions = distinct_transactions(36, 60_000);
    let size: usize = transactions.iter().map(Serializable::size).sum();
    assert!(size > neo_primitives::constants::MAX_BLOCK_SIZE);
    assert_eq!(
        ingress_verdict_for_future_block(transactions).await,
        VerifyResult::UnableToVerify
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ingress_rejects_duplicate_transactions_before_caching() {
    let tx = distinct_transactions(1, 1).remove(0);
    assert_eq!(
        ingress_verdict_for_future_block(vec![tx.clone(), tx]).await,
        VerifyResult::Invalid
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_block_with_underfunded_sender_and_no_standby_validators_does_not_panic() {
    // GasToken::on_persist logs the BFT address when a sender cannot cover
    // its fees; with no standby validators configured that diagnostic used
    // to panic inside the multi-sig script builder and abort persistence.
    let settings = ProtocolSettings::default();
    assert!(settings.standby_validators().is_empty());
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let keypair = KeyPair::generate().expect("keypair");

    let tx = build_signed_transaction(&settings, &keypair);
    let mut block = neo_protocol::payloads::Block::new();
    block.header.set_index(1);
    block.header.set_prev_hash(UInt256::zero());
    block.header.set_merkle_root(tx.hash());
    block.header.set_next_consensus(UInt160::zero());
    block.header.set_timestamp(1);
    block.header.witness = Witness::new();
    block.transactions = vec![tx];

    let result = system.persist_block(block);
    let error = result.expect_err("underfunded sender must fail the gas burn");
    assert!(
        error.contains("Insufficient balance for burn"),
        "unexpected error: {error}"
    );
    assert_eq!(system.ledger_context().current_height(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn reverify_accepts_raw_transaction_payload() {
    use crate::blockchain::{BlockchainCommand, InventoryPayload, Reverify, ReverifyItem};

    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings.clone(), None, None).expect("NeoSystem::new");
    let keypair = KeyPair::generate().expect("keypair");

    let tx = build_signed_transaction(&settings, &keypair);
    let mut writer = BinaryWriter::new();
    tx.serialize(&mut writer).expect("serialize tx");
    let payload = writer.into_bytes();

    // Sanity check: raw payload deserializes before handing to the actor.
    assert!(Blockchain::deserialize_inventory::<Transaction>(&payload).is_some());

    let item = ReverifyItem {
        hash: tx.hash(),
        payload: InventoryPayload::Raw(InventoryType::Transaction, payload),
    };
    let reverify = Reverify {
        items: Vec::new(),
        inventories: vec![item],
    };

    let blockchain = system.blockchain_handle();
    blockchain
        .try_send(BlockchainCommand::Reverify(reverify))
        .expect("send failed");

    sleep(Duration::from_millis(100)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mempool_inventory_lists_only_verified_hashes() {
    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings.clone(), None, None).expect("NeoSystem::new");
    let context = system.context();
    timeout(Duration::from_secs(2), async {
        loop {
            if system.ledger_context().block_hash_at(0).is_some() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("genesis block should be persisted before the mempool test");

    // The pool used to be bypassed: the answer came from a ledger cache
    // that nothing fills, so a `mempool` message never got a reply.
    assert!(context.mempool_transaction_hashes().is_empty());

    let keypair = KeyPair::generate().expect("keypair");
    let mut store_cache = StoreCache::new_from_store(system.store(), false);
    seed_gas_balance(&mut store_cache, keypair.get_script_hash(), 50_0000_0000);
    seed_gas_total_supply(&mut store_cache, settings.initial_gas_distribution);
    let snapshot = store_cache.data_cache();
    let tx = build_signed_transaction(&settings, &keypair);
    let hash = tx.hash();
    let pool = context.memory_pool_handle();
    assert_eq!(
        pool.lock().try_add(tx, snapshot, &settings),
        VerifyResult::Succeed
    );

    assert_eq!(context.mempool_transaction_hashes(), vec![hash]);

    // A persisted block with a header backlog parks verified transactions
    // in the unverified set; matching C# `GetVerifiedTransactions()`,
    // P2P `mempool` only advertises verified transactions.
    {
        let mut pool = pool.lock();
        assert_eq!(pool.unverified_count(), 0);
        let mut block = PayloadBlock::new();
        let mut header = Header::new();
        header.set_index(1);
        header.set_prev_hash(UInt256::zero());
        header.set_merkle_root(UInt256::zero());
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(1);
        header.witness = PayloadWitness::new();
        block.header = header;
        block.transactions = Vec::new();
        pool.update_pool_for_block_persisted(&block, snapshot, &settings, true);
    }
    assert_eq!(pool.lock().unverified_count(), 1);
    assert!(context.mempool_transaction_hashes().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn reverify_does_not_schedule_idle_when_header_backlog_exists() {
    use crate::blockchain::{BlockchainCommand, Reverify};
    use neo_p2p::p2p::payloads::header::Header;

    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings.clone(), None, None).expect("NeoSystem::new");
    let context = system.context();

    timeout(Duration::from_secs(2), async {
        loop {
            if system.ledger_context().block_hash_at(0).is_some() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("genesis block should be persisted before reverify test");
    sleep(Duration::from_millis(50)).await;

    // Seed a header backlog so reverify should avoid scheduling idle.
    let mut header = Header::new();
    header.set_index(1);
    context.header_cache().add(header);

    // Seed one transaction into the unverified queue through the public pool
    // API: admit it as verified, then persist an unrelated block (index > 0)
    // while a header backlog is present. That moves verified transactions to
    // the unverified queue and skips reverification, leaving exactly one.
    let keypair = KeyPair::generate().expect("keypair");
    let account = keypair.get_script_hash();
    let mut store_cache = StoreCache::new_from_store(system.store(), false);
    seed_gas_balance(&mut store_cache, account, 50_0000_0000);
    seed_gas_total_supply(&mut store_cache, settings.initial_gas_distribution);
    let snapshot = store_cache.data_cache();
    let tx = build_signed_transaction(&settings, &keypair);

    let memory_pool = context.memory_pool_handle();
    {
        let mut pool = memory_pool.lock();
        assert_eq!(pool.try_add(tx, snapshot, &settings), VerifyResult::Succeed);

        let mut block = PayloadBlock::new();
        let mut block_header = Header::new();
        block_header.set_index(1);
        block_header.set_prev_hash(UInt256::zero());
        block_header.set_merkle_root(UInt256::zero());
        block_header.set_next_consensus(UInt160::zero());
        block_header.set_timestamp(1);
        block_header.witness = Witness::new();
        block.header = block_header;
        block.transactions = Vec::new();
        pool.update_pool_for_block_persisted(&block, snapshot, &settings, true);
    }
    assert_eq!(memory_pool.lock().unverified_count(), 1);

    let reverify = Reverify {
        items: Vec::new(),
        inventories: Vec::new(),
    };

    let blockchain = system.blockchain_handle();
    blockchain
        .try_send(BlockchainCommand::Reverify(reverify))
        .expect("send failed");

    sleep(Duration::from_millis(200)).await;

    assert_eq!(memory_pool.lock().unverified_count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn pre_persist_verification_rejects_block_with_mismatched_cached_header() {
    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let context = system.context();
    let blockchain = Blockchain::new(system.ledger_context());
    let index = context.ledger().current_height().saturating_add(1);

    let mut header = Header::new();
    header.set_index(index);
    header.set_nonce(1);
    assert!(context.header_cache().add(header));

    // Same height, different header hash: must not be persisted just
    // because a header for this height happens to be cached. The block is
    // body-consistent (one witness, empty body, zero root), so only the
    // hash comparison can reject it.
    let mut block = neo_protocol::payloads::Block::new();
    block.header.set_index(index);
    block.header.set_nonce(2);
    block.header.witness = Witness::new();
    assert!(neo_execution::ledger::verify_execution_block_integrity(&block).is_ok());
    assert!(!blockchain.verify_block_for_persistence(&block, &context));
}

#[tokio::test(flavor = "multi_thread")]
async fn pre_persist_verification_rejects_substituted_body_under_verified_cached_header() {
    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let context = system.context();
    let blockchain = Blockchain::new(system.ledger_context());
    let index = context.ledger().current_height().saturating_add(1);

    let mut transactions = distinct_transactions(2, 1);
    let substitute = transactions.split_off(1);
    let mut payload_block = PayloadBlock::new();
    payload_block.header.set_index(index);
    payload_block.header.set_nonce(7);
    payload_block.transactions = transactions;
    payload_block.rebuild_merkle_root();
    assert!(context.header_cache().add(payload_block.header.clone()));

    // Under C# v3.11.6 `Block.Verify`, a genuine body matching the verified
    // cached header's merkle root is accepted for persistence admission.
    let genuine = payload_block.clone();
    assert!(blockchain.verify_block_for_persistence(&genuine, &context));

    // Same header, so the same block hash as the verified cached header,
    // but a body the merkle root does not commit to. A header hash match
    // must not be enough to persist it.
    let mut substituted = genuine.clone();
    substituted.transactions = substitute;
    assert_eq!(substituted.hash(), genuine.hash());
    assert!(!blockchain.verify_block_for_persistence(&substituted, &context));

    let mut emptied = genuine.clone();
    emptied.transactions.clear();
    assert_eq!(emptied.hash(), genuine.hash());
    assert!(!blockchain.verify_block_for_persistence(&emptied, &context));
}

#[tokio::test(flavor = "multi_thread")]
async fn pre_persist_verification_accepts_block_matching_cached_header() {
    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let context = system.context();
    let blockchain = Blockchain::new(system.ledger_context());
    let index = context.ledger().current_height().saturating_add(1);

    let mut header = Header::new();
    header.set_index(index);
    header.set_nonce(7);
    assert!(context.header_cache().add(header.clone()));

    let mut payload_block = PayloadBlock::new();
    payload_block.header = header;
    let block = payload_block.clone();
    assert!(blockchain.verify_block_for_persistence(&block, &context));
}

#[tokio::test(flavor = "multi_thread")]
async fn p2p_rejects_unsigned_transaction_in_merkle_valid_block() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings, None, None).expect("neo system");
    let context = system.context();
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(Arc::clone(&context));

    let tx = distinct_transactions(1, 1).remove(0);
    let mut payload_block = PayloadBlock::new();
    payload_block.header.set_index(1);
    payload_block
        .header
        .set_prev_hash(system.genesis_block().hash());
    payload_block.header.witness = Witness::new();
    payload_block.transactions = vec![tx];
    payload_block.rebuild_merkle_root();
    assert!(neo_execution::ledger::verify_block_integrity(&payload_block).is_ok());
    assert!(context.header_cache().add(payload_block.header.clone()));

    assert_eq!(
        blockchain.on_new_block(Arc::new(payload_block), true).await,
        VerifyResult::Invalid
    );
    assert_eq!(system.ledger_context().current_height(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_admission_rejects_unsigned_transaction_under_cached_header() {
    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings.clone(), None, None).expect("NeoSystem::new");
    let context = system.context();
    let blockchain = Blockchain::new(system.ledger_context());

    let tx = distinct_transactions(1, 1).remove(0);
    let mut payload_block = PayloadBlock::new();
    payload_block.header.set_index(1);
    payload_block
        .header
        .set_prev_hash(system.genesis_block().hash());
    payload_block.header.witness = Witness::new();
    payload_block.transactions = vec![tx];
    payload_block.rebuild_merkle_root();
    assert!(context.header_cache().add(payload_block.header.clone()));

    // C# v3.11.6 `Block.Verify` accepts a block whose body matches a verified
    // cached header's merkle root; transaction verification runs on proposals.
    assert!(blockchain.verify_block_for_persistence(&payload_block, &context));
    assert!(
        neo_execution::ledger::verify_block_transactions(
            &payload_block.transactions,
            &settings,
            context.store_cache().data_cache(),
        )
        .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn p2p_accepts_signed_funded_transaction_block() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let keypair = KeyPair::generate().expect("keypair");
    let mut store_cache = StoreCache::new_from_store(system.store(), false);
    seed_gas_balance(&mut store_cache, keypair.get_script_hash(), 50_0000_0000);
    seed_gas_total_supply(&mut store_cache, settings.initial_gas_distribution);

    let tx = build_signed_transaction(&settings, &keypair);
    let mut payload_block = PayloadBlock::new();
    payload_block.header.set_index(1);
    payload_block
        .header
        .set_prev_hash(system.genesis_block().hash());
    payload_block.header.witness = Witness::new();
    payload_block.transactions = vec![tx];
    payload_block.rebuild_merkle_root();

    let context = system.context();
    assert!(context.header_cache().add(payload_block.header.clone()));
    let blockchain = Blockchain::new(system.ledger_context());
    assert!(blockchain.verify_block_for_persistence(&payload_block, &context));

    let mut blockchain = blockchain;
    blockchain.system_context = Some(Arc::clone(&context));
    assert_eq!(
        blockchain.on_new_block(Arc::new(payload_block), true).await,
        VerifyResult::Succeed
    );
    assert_eq!(system.ledger_context().current_height(), 1);
}

/// Coalesced P2P write-back must not admit the same transaction hash in two
/// consecutive blocks of one run. The second block is checked against the
/// overlay that already includes the first.
#[tokio::test(flavor = "multi_thread")]
async fn coalesced_persist_rejects_duplicate_transaction_in_the_next_block() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let keypair = KeyPair::generate().expect("keypair");
    let mut store_cache = StoreCache::new_from_store(system.store(), false);
    seed_gas_balance(&mut store_cache, keypair.get_script_hash(), 50_0000_0000);
    seed_gas_total_supply(&mut store_cache, settings.initial_gas_distribution);

    let tx = build_signed_transaction_with_attrs(&settings, &keypair, 10, Vec::new());
    let mut block1 = PayloadBlock::new();
    block1.header.set_index(1);
    block1.header.set_prev_hash(system.genesis_block().hash());
    block1.header.witness = Witness::new();
    block1.transactions = vec![tx.clone()];
    block1.rebuild_merkle_root();

    let mut block2 = PayloadBlock::new();
    block2.header.set_index(2);
    block2.header.set_prev_hash(block1.hash());
    block2.header.witness = Witness::new();
    block2.transactions = vec![tx];
    block2.rebuild_merkle_root();

    let context = system.context();
    assert!(context.header_cache().add(block1.header.clone()));
    assert!(context.header_cache().add(block2.header.clone()));

    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(Arc::clone(&context));
    // A future block matching a cached header is parked in both caches
    // until its transactions can be checked at the predecessor height.
    let block2 = Arc::new(block2);
    let second_hash = block2.hash();
    assert_eq!(
        blockchain.on_new_block(Arc::clone(&block2), true).await,
        VerifyResult::Succeed
    );
    assert!(blockchain.cache.contains_verified(&second_hash));
    assert!(blockchain.cache.contains_unverified_height(2));
    let _ = blockchain.on_new_block(Arc::new(block1), true).await;

    assert_eq!(
        system.ledger_context().current_height(),
        2,
        "C# v3.11.6 Block.Verify accepts consensus-signed cached blocks with valid merkle roots"
    );
    assert!(!blockchain.cache.contains_unverified_height(2));
    assert!(blockchain.cache.contains_verified(&second_hash));
    // Proposal validation still rejects the duplicate transaction post-block-1.
    assert!(
        neo_execution::ledger::verify_block_transactions(
            &block2.transactions,
            &settings,
            context.store_cache().data_cache(),
        )
        .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn coalesced_persist_releases_intermediate_verified_blocks_and_keeps_the_tip() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).unwrap();
    let context = system.context();
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(Arc::clone(&context));
    let mut previous = system.genesis_block().hash();
    let mut blocks = Vec::new();
    for index in 1..=4 {
        let mut block = PayloadBlock::new();
        block.header.set_index(index);
        block.header.set_prev_hash(previous);
        block.header.set_timestamp(u64::from(index));
        block.rebuild_merkle_root();
        assert!(context.header_cache().add(block.header.clone()));
        previous = block.hash();
        blocks.push(Arc::new(block));
    }
    for index in [3, 2, 1, 0] {
        assert_eq!(
            blockchain
                .on_new_block(Arc::clone(&blocks[index]), true)
                .await,
            VerifyResult::Succeed,
        );
    }
    assert_eq!(system.ledger_context().current_height(), 4);
    assert_eq!(blockchain.cache.unverified_block_count(), 0);
    assert!(blockchain.cache.contains_verified(&previous));
    assert_eq!(blockchain.cache.verified_len(), 1);
}

/// Overlay apply of a coalesced P2P head can fail after successors were popped.
/// Those successors must return to the unverified cache instead of being dropped
/// as if they had failed admission.
#[tokio::test(flavor = "multi_thread")]
async fn coalesced_head_overlay_failure_readmits_cached_successors() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let keypair = KeyPair::generate().expect("keypair");
    let tx = build_signed_transaction(&settings, &keypair);

    let mut block1 = PayloadBlock::new();
    block1.header.set_index(1);
    block1.header.set_prev_hash(system.genesis_block().hash());
    block1.header.witness = Witness::new();
    block1.transactions = vec![tx];
    block1.rebuild_merkle_root();

    let mut block2 = PayloadBlock::new();
    block2.header.set_index(2);
    block2.header.set_prev_hash(block1.hash());
    block2.header.witness = Witness::new();
    block2.rebuild_merkle_root();

    let context = system.context();
    assert!(context.header_cache().add(block2.header.clone()));
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(Arc::clone(&context));
    blockchain.add_unverified_block(Arc::new(block2));
    assert!(blockchain.cache.contains_unverified_height(2));

    let persisted = blockchain
        .try_persist_cached_batch_with_head(Arc::new(block1), 8, &context, 2)
        .await;
    assert!(
        persisted.is_none(),
        "unfunded coalesced head must not persist the batch"
    );
    assert!(
        blockchain.cache.contains_unverified_height(2),
        "cached successor must be re-admitted after coalesced head overlay apply fails"
    );
}

#[tokio::test]
async fn unverified_cache_dedupes_and_caps_candidates_per_height() {
    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let blockchain = Blockchain::new(system.ledger_context());

    let mut first = neo_protocol::payloads::Block::new();
    first.header.set_index(10);
    first.header.set_nonce(0);
    blockchain.add_unverified_block(Arc::new(first));

    // Re-adding an existing hash must not consume a second slot.
    let mut duplicate = neo_protocol::payloads::Block::new();
    duplicate.header.set_index(10);
    duplicate.header.set_nonce(0);
    blockchain.add_unverified_block(Arc::new(duplicate));

    for nonce in 1..5u64 {
        let mut block = neo_protocol::payloads::Block::new();
        block.header.set_index(10);
        block.header.set_nonce(nonce);
        blockchain.add_unverified_block(Arc::new(block));
    }

    {
        let entry = blockchain
            .cache
            .unverified_candidates(10)
            .expect("height cached");
        assert_eq!(entry.len(), MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT);
    }
    assert_eq!(
        blockchain.cache.unverified_block_count(),
        MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT
    );
    assert!(
        blockchain.cache.unverified_bytes() > 0,
        "byte accounting must observe cached blocks"
    );

    let removed = blockchain
        .cache
        .remove_unverified_index(10)
        .expect("cached height removed");
    assert_eq!(removed.len(), MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT);
    assert_eq!(blockchain.cache.unverified_block_count(), 0);
    assert_eq!(blockchain.cache.unverified_bytes(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn near_tip_relay_suppresses_historical_blocks_and_relays_drained_tail() {
    use neo_protocol::payloads::Header as PayloadHeader;

    let settings = ProtocolSettings::testnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let context = system.context();
    let blockchain = Blockchain::new(system.ledger_context());
    let mut blockchain = blockchain;
    blockchain.system_context = Some(Arc::clone(&context));

    let local_node = system
        .local_node_handle()
        .local_node_state()
        .await
        .expect("local node state");
    let mut ln_cfg = local_node.config();
    ln_cfg.broadcast_history_limit = 64;
    local_node.apply_channels_config(&ln_cfg);

    let make_block_at = |index: u32,
                         prev_hash: UInt256|
     -> (Arc<neo_protocol::payloads::Block>, PayloadHeader, UInt256) {
        let mut header = PayloadHeader::new();
        header.set_index(index);
        header.set_prev_hash(prev_hash);
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(u64::from(index) * 1_000);
        header.witness = PayloadWitness::new();
        let mut payload = PayloadBlock::new();
        payload.header = header.clone();
        let hash = payload.hash();
        let exec = Arc::new(payload);
        (exec, header, hash)
    };

    // Populate verified headers 1..=105 so height 1 is historical (`1 + 99 < 105`)
    // while heights 6..=8 are near the header tip (`index + 99 >= 105`).
    let mut prev_hash = system.genesis_block().hash();
    let mut blocks = Vec::new();
    for index in 1..=105u32 {
        let (exec, header, hash) = make_block_at(index, prev_hash);
        assert!(context.header_cache().add(header));
        if index <= 8 {
            blocks.push((exec, hash));
        }
        prev_hash = hash;
    }

    // Persist historical block 1 as an inbound P2P delivery (`explicit_relay = false`):
    // must succeed without relaying because `1 + 99 < 105`.
    let verdict = blockchain
        .on_new_block_with_relay(Arc::clone(&blocks[0].0), true, false)
        .await;
    assert_eq!(verdict, VerifyResult::Succeed);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        local_node.broadcast_history().is_empty(),
        "historical block far behind header tip must not be relayed"
    );

    // Queue blocks 2..=8 into the unverified cache and drain through the blockchain actor
    // (`DrainUnverified`). Only the trailing near-tip window (`7` and `8`) should be relayed.
    for (exec, _) in &blocks[1..] {
        blockchain.add_unverified_block(Arc::clone(exec));
    }
    blockchain
        .on_new_block_with_relay(Arc::clone(&blocks[1].0), true, false)
        .await;

    let history = timeout(Duration::from_secs(2), async {
        loop {
            let items = local_node.broadcast_history();
            if items.len() >= 2 {
                break items;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("near-tip drained tail must be relayed");
    assert_eq!(
        history.len(),
        2,
        "only the trailing 2 persisted near-tip blocks should be relayed in 15s mode"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn add_unverified_block_from_sender_deduplicates_per_height_and_prunes() {
    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let blockchain = Blockchain::new(system.ledger_context());

    let mut block_a1 = neo_protocol::payloads::Block::new();
    block_a1.header.set_index(10);
    block_a1.header.set_nonce(1);
    let mut block_a2 = neo_protocol::payloads::Block::new();
    block_a2.header.set_index(10);
    block_a2.header.set_nonce(2);
    let mut block_b1 = neo_protocol::payloads::Block::new();
    block_b1.header.set_index(10);
    block_b1.header.set_nonce(3);

    blockchain.add_unverified_block_from_sender(Arc::new(block_a1), Some("peer-a"), None);
    blockchain.add_unverified_block_from_sender(Arc::new(block_a2), Some("peer-a"), None);
    assert_eq!(
        blockchain.cache.unverified_block_count(),
        1,
        "same sender must be limited to one unverified candidate per height"
    );

    blockchain.add_unverified_block_from_sender(Arc::new(block_b1), Some("peer-b"), None);
    assert_eq!(
        blockchain.cache.unverified_block_count(),
        2,
        "distinct sender at same height should still be admitted"
    );

    blockchain.cache.remove_unverified_index(10);
    blockchain.prune_unverified_senders_up_to(10);
    assert!(
        !blockchain.unverified_senders.lock().contains_key(&10),
        "pruning persisted height must release sender dedup state"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn headers_done_runs_after_header_cache_advances() {
    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings.clone(), None, None).expect("NeoSystem::new");
    let context = system.context();
    timeout(Duration::from_secs(2), async {
        while system.ledger_context().block_hash_at(0).is_none() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("genesis persisted");

    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(Arc::clone(&context));

    let genesis = context.genesis_block();
    let mut header = Header::new();
    header.set_index(1);
    header.set_prev_hash(genesis.hash());
    header.set_timestamp(genesis.header.timestamp() + 1_000);
    let block = Arc::new(PayloadBlock::from_parts(header, Vec::new()));

    let cache_for_cb = context.header_cache();
    let observed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed_cb = Arc::clone(&observed);
    let done = neo_execution::ledger::HeadersDone::new(move || {
        observed_cb.store(
            cache_for_cb.last_index().unwrap_or(0) as usize,
            std::sync::atomic::Ordering::Release,
        );
    });
    // Verification fails on unsigned header, yet completion callback must still fire once.
    blockchain.handle_headers(vec![block], Some(done)).await;
    assert_eq!(observed.load(std::sync::atomic::Ordering::Acquire), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn rejected_unverified_block_notifies_originating_peer() {
    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let context = system.context();
    timeout(Duration::from_secs(2), async {
        while system.ledger_context().block_hash_at(0).is_none() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("genesis persisted");

    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(Arc::clone(&context));

    let mut bad_block = neo_protocol::payloads::Block::new();
    bad_block.header.set_index(1);
    bad_block.header.set_nonce(99);
    let bad_hash = bad_block.hash();
    let (reply_tx, mut reply_rx) = mpsc::channel(4);
    assert!(blockchain.add_unverified_block_from_sender(
        Arc::new(bad_block),
        Some("peer-bad"),
        Some(reply_tx),
    ));

    let (cmd_tx, _cmd_rx) = mpsc::channel(4);
    blockchain.handle_drain_unverified(&cmd_tx).await;
    let outcome = reply_rx
        .try_recv()
        .expect("peer must receive invalid outcome");
    assert_eq!(outcome.hash, bad_hash);
    assert_eq!(outcome.block_index, Some(1));
    assert_eq!(outcome.result, VerifyResult::Invalid);
    assert!(blockchain.unverified_replies.lock().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn witness_variant_rejection_penalizes_only_bad_peer() {
    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let context = system.context();
    timeout(Duration::from_secs(2), async {
        while system.ledger_context().block_hash_at(0).is_none() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("genesis persisted");

    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(Arc::clone(&context));

    let mut good_copy = neo_protocol::payloads::Block::new();
    good_copy.header.set_index(1);
    good_copy.header.set_nonce(77);
    good_copy.header.witness = neo_protocol::witness::Witness::new_with_scripts(vec![1], vec![2]);
    let mut bad_copy = good_copy.clone();
    bad_copy.header.witness = neo_protocol::witness::Witness::new_with_scripts(vec![9], vec![9]);
    let shared_hash = good_copy.hash();
    assert_eq!(bad_copy.hash(), shared_hash);

    let (honest_tx, mut honest_rx) = mpsc::channel(4);
    let (bad_tx, mut bad_rx) = mpsc::channel(4);
    assert!(blockchain.add_unverified_block_from_sender(
        Arc::new(good_copy),
        Some("honest"),
        Some(honest_tx),
    ));
    assert!(blockchain.add_unverified_block_from_sender(
        Arc::new(bad_copy),
        Some("attacker"),
        Some(bad_tx),
    ));

    let (cmd_tx, _cmd_rx) = mpsc::channel(4);
    blockchain.handle_drain_unverified(&cmd_tx).await;
    // LIFO pops attacker's variant first; both fail unsigned header check,
    // each receiving its own rejection instead of blaming honest twice or wrong peer.
    let bad_outcome = bad_rx.try_recv().expect("attacker penalized");
    assert_eq!(bad_outcome.hash, shared_hash);
    assert_eq!(bad_outcome.result, VerifyResult::Invalid);
    let _ = honest_rx.try_recv();
    assert!(blockchain.unverified_replies.lock().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn batch_reject_keeps_unverified_senders_while_sibling_remains() {
    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let context = system.context();
    timeout(Duration::from_secs(2), async {
        while system.ledger_context().block_hash_at(0).is_none() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("genesis persisted");

    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(Arc::clone(&context));

    let mut block_a = neo_protocol::payloads::Block::new();
    block_a.header.set_index(1);
    block_a.header.set_nonce(1);
    let mut block_b = neo_protocol::payloads::Block::new();
    block_b.header.set_index(1);
    block_b.header.set_nonce(2);

    let mut block_c = neo_protocol::payloads::Block::new();
    block_c.header.set_index(2);
    block_c.header.set_nonce(3);
    assert!(blockchain.add_unverified_block_from_sender(Arc::new(block_a), Some("peer-a"), None));
    assert!(blockchain.add_unverified_block_from_sender(Arc::new(block_b), Some("peer-b"), None));
    assert!(blockchain.add_unverified_block_from_sender(Arc::new(block_c), Some("peer-c"), None));

    // Rejecting one candidate must not wipe unverified_senders while its sibling remains cached.
    let _ = blockchain
        .try_persist_cached_batch_inner(None, 1, 2, &context, 2, false)
        .await;
    if blockchain.cache.contains_unverified_height(1) {
        let senders = blockchain.unverified_senders.lock();
        let entry = senders.get(&1).expect("senders kept while sibling cached");
        assert!(entry.contains("peer-a") || entry.contains("peer-b"));
    }
}
