#![allow(dead_code, unused_imports)]

use super::super::*;
use super::super::{
    Blockchain, ImportDisposition, InventoryCacheKey, InventoryPayload,
    MAX_REVERIFY_INVENTORY_CACHE, STATE_SERVICE_CATEGORY, StateRoot, VerifyResult,
    classify_import_block,
};
use super::*;
use crate::NeoSystem;
use crate::events::handlers::CoreResult;
use crate::i_event_handlers::CommittingHandler;
use crate::network::p2p::get_sign_data_vec;
use crate::network::p2p::payloads::extensible_payload::ExtensiblePayload;
use crate::network::p2p::payloads::{
    InventoryType, block::Block as PayloadBlock, header::Header, transaction::Transaction,
};
use crate::state_service::StateServiceSettings;
use neo_codec::BinaryWriter;
use neo_codec::Serializable;
use neo_ledger::{LedgerContext, MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT};
use neo_native_contracts::fungible_token::{PREFIX_ACCOUNT, PREFIX_TOTAL_SUPPLY};
use neo_native_contracts::gas_token::GasToken;
use neo_native_contracts::{AccountState, NativeContract, Role, role_management::RoleManagement};
use neo_primitives::WitnessScope;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::conflicts::Conflicts;
use neo_protocol::payloads::signer::Signer;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_protocol::witness::Witness as PayloadWitness;
use neo_protocol::witness::Witness;
use neo_smart_contract::Contract;
use neo_smart_contract::error::CoreError;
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

    let mut block = neo_protocol::execution::Block::default();
    block.header.index = 1;
    block.header.previous_hash = UInt256::zero();
    block.header.merkle_root = UInt256::zero();
    block.header.next_consensus = UInt160::zero();
    block.header.timestamp = 1;
    block.header.witnesses = vec![Witness::new()];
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
    let system = NeoSystem::new(settings.clone(), None, None).expect("NeoSystem::new");
    let blockchain = system.blockchain_actor();

    // Genesis is block 0. Current height is 0.
    // Send block 2 (future gap).
    let mut block = system.genesis_block().as_ref().clone();
    block.header.index = 2;

    let import = Import {
        block: Arc::new(block.clone()),
        blocks: vec![Arc::new(block)],
        verify: true,
    };

    blockchain
        .tell(BlockchainCommand::Import(import))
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
    let system = NeoSystem::new(settings.clone(), None, None).expect("NeoSystem::new");
    let blockchain = system.blockchain_actor();

    let mut block = system.genesis_block().as_ref().clone();
    block.header.index = 1;
    let invalid_prev = UInt256::from_bytes(&[1u8; 32]).expect("construct invalid prev hash");
    block.header.previous_hash = invalid_prev;

    let import = Import {
        block: Arc::new(block.clone()),
        blocks: vec![Arc::new(block)],
        verify: true,
    };

    blockchain
        .tell(BlockchainCommand::Import(import))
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

    let mut block = neo_protocol::execution::Block::default();
    block.header.index = 1;
    block.header.previous_hash = UInt256::zero();
    block.header.merkle_root = UInt256::zero();
    block.header.next_consensus = UInt160::zero();
    block.header.timestamp = 1;
    block.header.witnesses = vec![Witness::new()];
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
    let mut block = neo_protocol::execution::Block::default();
    block.header.index = 1;
    block.header.previous_hash = UInt256::zero();
    block.header.merkle_root = tx.hash();
    block.header.next_consensus = UInt160::zero();
    block.header.timestamp = 1;
    block.header.witnesses = vec![Witness::new()];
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

    let blockchain = system.blockchain_actor();
    blockchain
        .tell(BlockchainCommand::Reverify(reverify))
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
    use crate::network::p2p::payloads::header::Header;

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

    let blockchain = system.blockchain_actor();
    blockchain
        .tell(BlockchainCommand::Reverify(reverify))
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
    let mut block = neo_protocol::execution::Block::default();
    block.header.index = index;
    block.header.nonce = 2;
    block.header.witnesses = vec![Witness::new()];
    assert!(neo_ledger::verify_execution_block_integrity(&block).is_ok());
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

    // The genuine body under the verified cached header takes the fast path.
    let genuine = neo_protocol::execution::Block::from(&payload_block);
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
    let block = neo_protocol::execution::Block::from(&payload_block);
    assert!(blockchain.verify_block_for_persistence(&block, &context));
}

#[tokio::test]
async fn unverified_cache_dedupes_and_caps_candidates_per_height() {
    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let blockchain = Blockchain::new(system.ledger_context());

    let mut first = neo_protocol::execution::Block::default();
    first.header.index = 10;
    first.header.nonce = 0;
    blockchain.add_unverified_block(Arc::new(first)).await;

    // Re-adding an existing hash must not consume a second slot.
    let mut duplicate = neo_protocol::execution::Block::default();
    duplicate.header.index = 10;
    duplicate.header.nonce = 0;
    blockchain.add_unverified_block(Arc::new(duplicate)).await;

    for nonce in 1..5u64 {
        let mut block = neo_protocol::execution::Block::default();
        block.header.index = 10;
        block.header.nonce = nonce;
        blockchain.add_unverified_block(Arc::new(block)).await;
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
    use neo_protocol::execution::conversions::convert_payload_block;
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
     -> (Arc<neo_protocol::execution::Block>, PayloadHeader, UInt256) {
        let mut header = PayloadHeader::new();
        header.set_index(index);
        header.set_prev_hash(prev_hash);
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(u64::from(index) * 1_000);
        header.witness = PayloadWitness::new();
        let mut payload = PayloadBlock::new();
        payload.header = header.clone();
        let hash = payload.hash();
        let exec = Arc::new(convert_payload_block(&payload));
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
        blockchain.add_unverified_block(Arc::clone(exec)).await;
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
async fn new_with_shared_context_preserves_attachment_across_restarts() {
    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let context = system.context();
    let shared = Arc::new(parking_lot::RwLock::new(None));

    let first = Blockchain::new_with_shared_context(system.ledger_context(), Arc::clone(&shared));
    assert!(first.system_context.is_none());

    *shared.write() = Some(Arc::clone(&context));
    let restarted =
        Blockchain::new_with_shared_context(system.ledger_context(), Arc::clone(&shared));
    assert!(
        restarted.system_context.is_some(),
        "restarted actor constructed from shared context must retain AttachSystem state"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn add_unverified_block_from_sender_deduplicates_per_height_and_prunes() {
    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let blockchain = Blockchain::new(system.ledger_context());

    let mut block_a1 = neo_protocol::execution::Block::default();
    block_a1.header.index = 10;
    block_a1.header.nonce = 1;
    let mut block_a2 = neo_protocol::execution::Block::default();
    block_a2.header.index = 10;
    block_a2.header.nonce = 2;
    let mut block_b1 = neo_protocol::execution::Block::default();
    block_b1.header.index = 10;
    block_b1.header.nonce = 3;

    blockchain
        .add_unverified_block_from_sender(Arc::new(block_a1), Some("peer-a"))
        .await;
    blockchain
        .add_unverified_block_from_sender(Arc::new(block_a2), Some("peer-a"))
        .await;
    assert_eq!(
        blockchain.cache.unverified_block_count(),
        1,
        "same sender must be limited to one unverified candidate per height"
    );

    blockchain
        .add_unverified_block_from_sender(Arc::new(block_b1), Some("peer-b"))
        .await;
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
