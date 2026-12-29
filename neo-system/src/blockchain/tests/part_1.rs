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

#[test]
fn classify_import_block_returns_already_seen_for_past_height() {
    assert_eq!(classify_import_block(10, 5), ImportDisposition::AlreadySeen);
    assert_eq!(
        classify_import_block(10, 10),
        ImportDisposition::AlreadySeen
    );
}

#[test]
fn classify_import_block_returns_next_expected_when_in_sequence() {
    assert_eq!(classify_import_block(7, 8), ImportDisposition::NextExpected);
}

#[test]
fn classify_import_block_detects_future_gap() {
    assert_eq!(classify_import_block(3, 8), ImportDisposition::FutureGap);
}

#[tokio::test]
async fn inventory_cache_keeps_first_payload_for_duplicate_key() {
    let blockchain = test_blockchain();
    let key = inventory_cache_key(7);

    blockchain
        .inventory_cache_insert(key, raw_inventory_payload(1))
        .await;
    blockchain
        .inventory_cache_insert(key, raw_inventory_payload(2))
        .await;

    assert_eq!(
        cached_raw_bytes(&blockchain, &key).await,
        Some(raw_payload_bytes(1))
    );
}

#[tokio::test]
async fn inventory_cache_get_does_not_refresh_fifo_order() {
    let blockchain = test_blockchain();
    let first_key = inventory_cache_key(0);

    for index in 0..MAX_REVERIFY_INVENTORY_CACHE as u32 {
        blockchain
            .inventory_cache_insert(inventory_cache_key(index), raw_inventory_payload(index))
            .await;
    }

    assert_eq!(
        cached_raw_bytes(&blockchain, &first_key).await,
        Some(raw_payload_bytes(0))
    );

    blockchain
        .inventory_cache_insert(
            inventory_cache_key(MAX_REVERIFY_INVENTORY_CACHE as u32),
            raw_inventory_payload(MAX_REVERIFY_INVENTORY_CACHE as u32),
        )
        .await;

    assert_eq!(cached_raw_bytes(&blockchain, &first_key).await, None);
    assert_eq!(
        cached_raw_bytes(&blockchain, &inventory_cache_key(1)).await,
        Some(raw_payload_bytes(1))
    );
}

#[tokio::test]
async fn inventory_cache_duplicate_insert_does_not_refresh_fifo_order() {
    let blockchain = test_blockchain();
    let first_key = inventory_cache_key(0);

    for index in 0..MAX_REVERIFY_INVENTORY_CACHE as u32 {
        blockchain
            .inventory_cache_insert(inventory_cache_key(index), raw_inventory_payload(index))
            .await;
    }

    blockchain
        .inventory_cache_insert(first_key, raw_inventory_payload(999))
        .await;
    blockchain
        .inventory_cache_insert(
            inventory_cache_key(MAX_REVERIFY_INVENTORY_CACHE as u32),
            raw_inventory_payload(MAX_REVERIFY_INVENTORY_CACHE as u32),
        )
        .await;

    assert_eq!(cached_raw_bytes(&blockchain, &first_key).await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn state_service_payload_ingests_into_shared_state_store() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("state=debug"))
        .with_test_writer()
        .try_init();

    let mut settings = ProtocolSettings::mainnet();
    let keypair = KeyPair::generate().expect("generate keypair");
    let validator = keypair
        .get_public_key_point()
        .expect("public key point from keypair");
    settings.standby_committee = vec![validator.clone()];
    settings.validators_count = 1;
    settings.network = 0x42_4242;

    let system = NeoSystem::new_with_state_service(
        settings.clone(),
        None,
        None,
        Some(test_state_service_settings(settings.network)),
    )
    .expect("NeoSystem::new_with_state_service should succeed");
    let state_store = system
        .state_store()
        .expect("state store lookup")
        .expect("state store registered");

    let genesis_height = 0;
    timeout(Duration::from_secs(10), async {
        loop {
            if state_store.local_root_index() == genesis_height {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("genesis state root should be computed");

    // C# `StateRoot.Verify` requires `Index <= Ledger.CurrentIndex + 1`,
    // so against an unadvanced genesis store only height 1 is admissible.
    let height: u32 = 1;

    // Seed a RoleManagement designation for state validators so witness verification matches
    // Neo.Plugins.StateService rules.
    let mut store_cache = StoreCache::new_from_store(system.store(), false);
    let mut suffix = vec![Role::StateValidator as u8];
    suffix.extend_from_slice(&height.to_be_bytes());
    let key = StorageKey::new(RoleManagement::new().id(), suffix);
    let value = crate::state_service::test_support::serialize_role_public_keys(
        std::slice::from_ref(&validator),
    );
    store_cache
        .data_cache()
        .add(key, StorageItem::from_bytes(value));
    store_cache.commit();

    // Sanity check: RoleManagement designation should be visible through the verifier
    // snapshot provider used by StateRootVerifier::from_store.
    let verifier_snapshot = StoreCache::new_from_store(system.store(), true)
        .data_cache()
        .clone_cache();
    let designated = RoleManagement::new()
        .get_designated_by_role_at(&verifier_snapshot, Role::StateValidator, height)
        .expect("load designated validators");
    assert_eq!(designated.len(), 1);

    // A designated state validator signs the network root. The persistent
    // state store must validate its witness before advancing the index.
    let root_hash = UInt256::zero();

    let mut state_root = StateRoot::new_current(height, root_hash);
    let hash = state_root.hash();
    let mut sign_data = Vec::with_capacity(4 + hash.to_bytes().len());
    sign_data.extend_from_slice(&settings.network.to_le_bytes());
    sign_data.extend_from_slice(&hash.to_array());
    let signature = keypair.sign(&sign_data).expect("sign state root");
    let mut invocation = Vec::with_capacity(signature.len() + 2);
    invocation.push(OpCode::PUSHDATA1.byte());
    invocation.push(signature.len() as u8);
    invocation.extend_from_slice(&signature);
    let verification_script = Contract::create_multi_sig_redeem_script(1, &[validator]);
    state_root.witness = Some(PayloadWitness::new_with_scripts(
        invocation,
        verification_script,
    ));
    assert!(
        state_root.verify(&settings, &verifier_snapshot),
        "state root witness should verify against designated state validators"
    );

    let mut writer = BinaryWriter::new();
    state_root
        .serialize(&mut writer)
        .expect("serialize state root");
    // Neo.Plugins.StateService.Network.MessageType: StateRoot = 1.
    let mut payload_bytes = vec![1u8];
    payload_bytes.extend_from_slice(&writer.into_bytes());

    let mut payload = ExtensiblePayload::new();
    payload.category = STATE_SERVICE_CATEGORY.to_string();
    payload.valid_block_start = 0;
    payload.valid_block_end = height + 10;
    payload.sender = keypair.get_script_hash();
    payload.data = payload_bytes;
    sign_extensible_payload(&mut payload, &keypair, &settings);

    let blockchain = Blockchain::new(system.ledger_context());
    let accepted = blockchain
        .process_state_service_payload(&system.context(), &payload)
        .expect("state service payload");
    assert!(accepted);
    // Matching C# `StateStore`: a signed root for future height 1 is buffered in memory
    // (`_cache`) and promoted only once local height 1 commits with a matching root hash.
    assert_eq!(state_store.validated_root_index(), 0);

    let local_root = StateRoot::new_current(height, root_hash);
    let mut local_writer = StoreCache::new_from_store(system.store(), false);
    local_writer.data_cache().add(
        crate::state_service::record_schema::state_root_record_key(height),
        StorageItem::from_bytes(
            crate::state_service::record_schema::encode_state_root_record(&local_root),
        ),
    );
    local_writer.commit();
    assert!(state_store.on_new_state_root(local_root));
    assert_eq!(state_store.validated_root_index(), height as u64);
}

#[tokio::test(flavor = "multi_thread")]
async fn extensible_payload_requires_whitelisted_sender() {
    let mut settings = ProtocolSettings::mainnet();
    settings.network = 0x1122_3344;

    // Single validator/committee entry.
    let validator_keypair = KeyPair::generate().expect("generate validator keypair");
    let validator_pub = validator_keypair
        .get_public_key_point()
        .expect("validator public key");
    settings.standby_committee = vec![validator_pub];
    settings.validators_count = 1;

    let system = NeoSystem::new(settings.clone(), None, None).expect("NeoSystem::new");
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());

    // Sender that is not in committee/validators/state validators.
    let attacker = KeyPair::generate().expect("generate attacker keypair");

    let mut payload = ExtensiblePayload::new();
    payload.category = "test".to_string();
    payload.valid_block_start = 0;
    payload.valid_block_end = 10;
    payload.sender = attacker.get_script_hash();
    payload.data = vec![1, 2, 3];
    sign_extensible_payload(&mut payload, &attacker, &settings);

    let result = blockchain.on_new_extensible(payload).await;
    assert_eq!(result, VerifyResult::Invalid);
}

#[tokio::test(flavor = "multi_thread")]
async fn extensible_payload_accepts_validator_sender() {
    let mut settings = ProtocolSettings::mainnet();
    settings.network = 0x5566_7788;

    let validator_keypair = KeyPair::generate().expect("generate validator keypair");
    let validator_pub = validator_keypair
        .get_public_key_point()
        .expect("validator public key");
    settings.standby_committee = vec![validator_pub];
    settings.validators_count = 1;

    let system = NeoSystem::new(settings.clone(), None, None).expect("NeoSystem::new");
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());

    let mut payload = ExtensiblePayload::new();
    payload.category = "test".to_string();
    payload.valid_block_start = 0;
    payload.valid_block_end = 10;
    payload.sender = validator_keypair.get_script_hash();
    payload.data = vec![9, 8, 7];
    sign_extensible_payload(&mut payload, &validator_keypair, &settings);

    let result = blockchain.on_new_extensible(payload).await;
    assert_eq!(result, VerifyResult::Succeed);
}

#[tokio::test(flavor = "multi_thread")]
async fn extensible_payload_rejects_expired_height_and_invalid_witness() {
    let mut settings = ProtocolSettings::mainnet();
    settings.network = 0x5566_7788;

    let validator_keypair = KeyPair::generate().expect("generate validator keypair");
    let validator_pub = validator_keypair
        .get_public_key_point()
        .expect("validator public key");
    settings.standby_committee = vec![validator_pub];
    settings.validators_count = 1;

    let system = NeoSystem::new(settings.clone(), None, None).expect("NeoSystem::new");
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());

    // Unsigned / invalid witness must fail even for a whitelisted sender.
    let mut unsigned = ExtensiblePayload::new();
    unsigned.category = "test".to_string();
    unsigned.valid_block_start = 0;
    unsigned.valid_block_end = 10;
    unsigned.sender = validator_keypair.get_script_hash();
    unsigned.data = vec![1, 2, 3];
    assert_eq!(
        blockchain.on_new_extensible(unsigned).await,
        VerifyResult::Invalid
    );

    // Out-of-window valid_block_start > current_height (0) must fail.
    let mut future = ExtensiblePayload::new();
    future.category = "test".to_string();
    future.valid_block_start = 5;
    future.valid_block_end = 10;
    future.sender = validator_keypair.get_script_hash();
    future.data = vec![1, 2, 3];
    sign_extensible_payload(&mut future, &validator_keypair, &settings);
    assert_eq!(
        blockchain.on_new_extensible(future).await,
        VerifyResult::Invalid
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reverify_accepts_deserialized_payload() {
    use crate::blockchain::{BlockchainCommand, InventoryPayload, Reverify, ReverifyItem};

    let settings = ProtocolSettings::mainnet();
    let system = NeoSystem::new(settings.clone(), None, None).expect("NeoSystem::new");

    // We'll send a Reverify command with a Block payload.
    // Using genesis block for simplicity.
    let genesis = system.genesis_block();
    let item = ReverifyItem {
        hash: genesis.hash(),
        payload: InventoryPayload::Block(Arc::new(genesis.as_ref().clone())),
    };
    let reverify = Reverify {
        items: Vec::new(),
        inventories: vec![item],
    };

    // Send to blockchain loop
    let blockchain = system.blockchain_handle();
    blockchain
        .try_send(BlockchainCommand::Reverify(reverify))
        .expect("send failed");

    // Wait a bit for processing to ensure no crashes
    sleep(Duration::from_millis(100)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_accepts_valid_transaction_then_reports_already_in_pool() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let keypair = KeyPair::generate().expect("keypair");
    let account = keypair.get_script_hash();

    let mut store_cache = StoreCache::new_from_store(system.store(), false);
    seed_gas_balance(&mut store_cache, account, 50_0000_0000);

    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());

    let tx = build_signed_transaction(&settings, &keypair);
    assert_eq!(blockchain.on_new_transaction(&tx), VerifyResult::Succeed);
    assert_eq!(
        blockchain.on_new_transaction(&tx),
        VerifyResult::AlreadyInPool
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn actor_persist_failure_clears_state_service_staging_for_retry() {
    let settings = ProtocolSettings::default();
    let state_settings = test_state_service_settings(settings.network);
    let system = NeoSystem::new_with_state_service(settings, None, None, Some(state_settings))
        .expect("neo system with state service");
    let handler = Arc::new(FailOnceCommittingHandler {
        failed: AtomicBool::new(false),
    });
    system
        .register_committing_handler(handler)
        .expect("register committing handler");

    let mut block = neo_protocol::payloads::Block::new();
    block.header.set_index(1);
    block.header.set_prev_hash(UInt256::zero());
    block.header.set_merkle_root(UInt256::zero());
    block.header.set_next_consensus(UInt160::zero());
    block.header.set_timestamp(1);
    block.header.witness = Witness::new();

    let state_store = system
        .state_store()
        .expect("state store lookup")
        .expect("state service enabled");
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());
    let block = Arc::new(block);

    assert_eq!(
        blockchain.on_new_block(Arc::clone(&block), false).await,
        VerifyResult::Invalid
    );
    // The failed block must not advance the locally committed root index.
    assert_eq!(state_store.local_root_index(), 0);

    assert_eq!(
        blockchain.on_new_block(block, false).await,
        VerifyResult::Succeed
    );
    assert_eq!(state_store.local_root_index(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_completed_updates_memory_pool_during_fast_sync() {
    use neo_execution::ledger::PersistCompleted;

    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    system.context().enable_fast_sync_mode();
    let keypair = KeyPair::generate().expect("keypair");
    let account = keypair.get_script_hash();

    let mut store_cache = StoreCache::new_from_store(system.store(), false);
    seed_gas_balance(&mut store_cache, account, 50_0000_0000);
    seed_gas_total_supply(&mut store_cache, settings.initial_gas_distribution);

    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());
    let tx = build_signed_transaction(&settings, &keypair);
    assert_eq!(blockchain.on_new_transaction(&tx), VerifyResult::Succeed);
    let memory_pool = system.context().memory_pool_handle();
    assert!(memory_pool.lock().contains_key(&tx.hash()));

    let mut block = neo_protocol::payloads::Block::new();
    block.header.set_index(1);
    block.header.set_prev_hash(UInt256::zero());
    block.header.set_merkle_root(UInt256::zero());
    block.header.set_next_consensus(UInt160::zero());
    block.header.set_timestamp(1);
    block.header.witness = Witness::new();
    block.transactions = vec![tx.clone()];

    system.persist_block(block.clone()).expect("persist block");
    let mut blockchain = blockchain;
    blockchain.system_context = Some(system.context());
    blockchain
        .handle_persist_completed(PersistCompleted {
            block: Arc::new(block),
        })
        .await;

    assert!(!memory_pool.lock().contains_key(&tx.hash()));
}

#[tokio::test(flavor = "multi_thread")]
async fn operator_recheck_keeps_the_review_lock_and_retains_a_rejected_entry() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).unwrap();
    let keypair = KeyPair::generate().unwrap();
    let tx = build_signed_transaction(&settings, &keypair);
    let hash = tx.hash();
    let handle = system.mempool();
    assert!(handle.lock().insert_unverified(tx));
    let (original, false) = handle.lock().try_get_with_verified(&hash).unwrap() else {
        panic!("expected a pending entry");
    };
    let result = system.recheck_unverified_transaction(&hash, |pool| {
        assert!(handle.try_lock().is_none(), "review must be under the lock");
        assert!(pool.contains_key(&hash));
        Err("superseded")
    });
    assert!(matches!(result, Err("superseded")));
    let (after, verified) = handle.lock().try_get_with_verified(&hash).unwrap();
    assert!(Arc::ptr_eq(&original, &after));
    assert!(!verified);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn operator_hold_release_rechecks_the_original_transaction() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).unwrap();
    let keypair = KeyPair::generate().unwrap();
    let mut invalid = build_signed_transaction(&settings, &keypair);
    invalid.set_signers(Vec::new());
    let hash = invalid.hash();
    let pool = system.mempool();
    assert!(pool.lock().insert_unverified(invalid));
    let hold = pool
        .lock()
        .hold_transaction_until_expiry(&hash, "review", system.current_block_index(), 0)
        .unwrap();
    assert!(system.release_held_transaction(&hash, hold.id + 1).is_err());
    let reply = system.release_held_transaction(&hash, hold.id).unwrap();
    let outcome = timeout(Duration::from_secs(10), reply)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.result, VerifyResult::Invalid);
    assert!(!pool.lock().contains_key(&hash));
    assert_eq!(system.tx_firewall().active_count(), 0);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn operator_holds_follow_canonical_blocks_even_when_the_pool_is_empty() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).unwrap();
    let context = system.context();
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(Arc::clone(&context));
    let keypair = KeyPair::generate().unwrap();
    let mut store = StoreCache::new_from_store(system.store(), false);
    seed_gas_balance(&mut store, keypair.get_script_hash(), 50_0000_0000);
    seed_gas_total_supply(&mut store, settings.initial_gas_distribution);

    let pool = system.mempool();
    let fw = system.tx_firewall();
    let confirmed = build_signed_transaction_with_attrs(&settings, &keypair, 10, Vec::new());
    for tx in [1, 2, 3]
        .into_iter()
        .map(|end| build_signed_transaction_with_attrs(&settings, &keypair, end, Vec::new()))
        .chain(std::iter::once(confirmed.clone()))
    {
        assert_eq!(blockchain.on_new_transaction(&tx), VerifyResult::Succeed);
        pool.lock()
            .hold_transaction_until_expiry(&tx.hash(), "review", 0, 0)
            .unwrap();
    }
    assert_eq!(pool.lock().count(), 0);
    assert_eq!(
        blockchain.on_new_transaction(&confirmed),
        VerifyResult::PolicyFail
    );
    let mut previous = system.genesis_block().hash();
    let mut blocks = Vec::new();
    for index in 1..=5 {
        let mut block = PayloadBlock::new();
        block.header.set_index(index);
        block.header.set_prev_hash(previous);
        block.header.set_timestamp(u64::from(index));
        if index == 4 {
            block.transactions.push(confirmed.clone());
        }
        block.rebuild_merkle_root();
        assert!(context.header_cache().add(block.header.clone()));
        previous = block.hash();
        blocks.push(Arc::new(block));
    }

    // One empty block, an all-empty batch, then a mixed batch with the held
    // transaction in its first block. Cached future headers never expire holds.
    for (index, height, remaining) in [(0, 1, 3), (2, 1, 3), (1, 3, 1), (4, 3, 1), (3, 5, 0)] {
        let revision = fw.revision();
        let advanced = height > system.current_block_index();
        assert_eq!(
            blockchain
                .on_new_block(Arc::clone(&blocks[index]), true)
                .await,
            VerifyResult::Succeed
        );
        assert_eq!(system.current_block_index(), height);
        assert_eq!(fw.active_count(), remaining);
        assert_eq!(fw.revision() != revision, advanced);
        assert_eq!(fw.is_tx_hash_blacklisted(&confirmed.hash(), 0), height < 4);
    }
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_transaction_is_remembered_until_a_block_is_persisted() {
    use crate::blockchain::BlockchainCommand;
    use neo_execution::ledger::PersistCompleted;

    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let context = system.context();
    let keypair = KeyPair::generate().expect("keypair");
    let mut store_cache = StoreCache::new_from_store(system.store(), false);
    seed_gas_balance(&mut store_cache, keypair.get_script_hash(), 50_0000_0000);

    let mut refused = build_signed_transaction(&settings, &keypair);
    refused.set_signers(Vec::new());
    let accepted = build_signed_transaction(&settings, &keypair);
    for transaction in [refused.clone(), accepted.clone()] {
        context
            .tx_router
            .try_enqueue_preverify(transaction, false)
            .expect("enqueue preverification");
    }
    timeout(Duration::from_secs(10), async {
        while !context.is_recently_rejected(&refused.hash()) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the refused transaction is remembered");
    assert!(!context.is_recently_rejected(&accepted.hash()));

    let mut block = neo_protocol::payloads::Block::new();
    block.header.set_index(1);
    block.header.set_prev_hash(UInt256::zero());
    block.header.set_merkle_root(UInt256::zero());
    block.header.set_next_consensus(UInt160::zero());
    block.header.set_timestamp(1);
    block.header.witness = Witness::new();
    system.persist_block(block.clone()).expect("persist block");
    system
        .blockchain_handle()
        .try_send(BlockchainCommand::PersistCompleted(PersistCompleted {
            block: Arc::new(block),
        }))
        .expect("send");
    timeout(Duration::from_secs(10), async {
        while context.is_recently_rejected(&refused.hash()) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the refusal is forgotten once a block is persisted");
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_rejects_mismatched_signers_and_witnesses() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let keypair = KeyPair::generate().expect("keypair");

    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());

    let mut tx = build_signed_transaction(&settings, &keypair);
    tx.set_signers(Vec::new());

    assert_eq!(blockchain.on_new_transaction(&tx), VerifyResult::Invalid);
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_rejects_unserializable_transaction_hash_before_pool_checks() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");

    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(system.context());

    let tx = transaction_with_oversized_script();

    assert_eq!(blockchain.on_new_transaction(&tx), VerifyResult::Invalid);
    assert!(
        !system
            .context()
            .memory_pool_handle()
            .lock()
            .contains_key(&UInt256::zero())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn complete_persist_removes_block_header_before_mempool_reverification() {
    use neo_execution::ledger::PersistCompleted;

    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let context = system.context();
    let keypair = KeyPair::generate().expect("keypair");
    let mut store_cache = StoreCache::new_from_store(system.store(), false);
    seed_gas_balance(&mut store_cache, keypair.get_script_hash(), 50_0000_0000);

    let tx = build_signed_transaction_with_attrs(&settings, &keypair, 100, Vec::new());
    let tx_hash = tx.hash();
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(Arc::clone(&context));

    assert_eq!(blockchain.on_new_transaction(&tx), VerifyResult::Succeed);
    assert_eq!(context.memory_pool_handle().lock().verified_count(), 1);
    assert_eq!(context.memory_pool_handle().lock().unverified_count(), 0);

    // Pre-populate header_cache with block 1's own header (as happens when headers
    // arrive before the tip block). Persisting block 1 must clear height 1 from
    // header_cache BEFORE checking for a header backlog so surviving mempool txs
    // are immediately reverified rather than stranded in `unverified`.
    let mut block = neo_protocol::payloads::Block::new();
    block.header.set_index(1);
    block.header.set_prev_hash(UInt256::zero());
    block.header.set_merkle_root(UInt256::zero());
    block.header.set_next_consensus(UInt160::zero());
    block.header.set_timestamp(1);
    block.header.witness = Witness::new();
    let payload_block = block.clone();
    context.header_cache().add(payload_block.header);
    assert_eq!(context.header_cache().count(), 1);

    system
        .persist_block(block.clone())
        .expect("persist block 1");
    blockchain
        .handle_persist_completed(PersistCompleted {
            block: Arc::new(block),
        })
        .await;

    assert_eq!(context.header_cache().count(), 0);
    let pool = context.memory_pool_handle();
    let guard = pool.lock();
    assert!(guard.contains_key(&tx_hash));
    assert_eq!(
        guard.verified_count(),
        1,
        "surviving mempool tx must remain verified after synced tip persist"
    );
    assert_eq!(
        guard.unverified_count(),
        0,
        "surviving mempool tx must not be stranded in unverified"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_precheck_reverifies_and_precedence_matches_ledger_and_pool() {
    use neo_execution::ledger::PreverifyCompleted;
    use neo_protocol::payloads::{NotValidBefore, TransactionAttribute};

    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).unwrap();
    let context = system.context();
    let mut blockchain = Blockchain::new(system.ledger_context());
    blockchain.system_context = Some(Arc::clone(&context));
    let keypair = KeyPair::generate().unwrap();
    let mut store = StoreCache::new_from_store(system.store(), false);
    seed_gas_balance(&mut store, keypair.get_script_hash(), 50_0000_0000);
    seed_gas_total_supply(&mut store, settings.initial_gas_distribution);

    // 1. Persisted tx with valid_until_block <= 1: stale Expired precheck must report AlreadyExists.
    let confirmed = build_signed_transaction_with_attrs(&settings, &keypair, 1, Vec::new());
    let mut block = PayloadBlock::new();
    block.header.set_index(1);
    block.header.set_prev_hash(system.genesis_block().hash());
    block.header.set_timestamp(1);
    block.transactions.push(confirmed.clone());
    block.rebuild_merkle_root();
    assert!(context.header_cache().add(block.header.clone()));
    assert_eq!(
        blockchain.on_new_block(Arc::new(block), true).await,
        VerifyResult::Succeed
    );

    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    blockchain.handle_preverify_completed(
        PreverifyCompleted {
            hash: confirmed.hash(),
            result: VerifyResult::Expired,
            transaction: confirmed.clone(),
            relay: false,
            classified_witnesses: None,
            precheck_height: Some(1),
        },
        Some(crate::blockchain::RelayReply::Oneshot(reply_tx)),
    );
    assert_eq!(reply_rx.await.unwrap().result, VerifyResult::AlreadyExists);

    // 2. Stale height-0 InvalidAttribute (NotValidBefore(1)) arriving at height 1 reverifies and succeeds
    //    without poisoning recent_rejects.
    let future_tx = build_signed_transaction_with_attrs(
        &settings,
        &keypair,
        20,
        vec![TransactionAttribute::NotValidBefore(NotValidBefore::new(1))],
    );
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    blockchain.handle_preverify_completed(
        PreverifyCompleted {
            hash: future_tx.hash(),
            result: VerifyResult::InvalidAttribute,
            transaction: future_tx.clone(),
            relay: false,
            classified_witnesses: None,
            precheck_height: Some(0),
        },
        Some(crate::blockchain::RelayReply::Oneshot(reply_tx)),
    );
    assert_eq!(reply_rx.await.unwrap().result, VerifyResult::Succeed);
    assert!(!context.is_recently_rejected(&future_tx.hash()));

    // 3. Re-submitting tx already in pool with stale PolicyFail must report AlreadyInPool.
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    blockchain.handle_preverify_completed(
        PreverifyCompleted {
            hash: future_tx.hash(),
            result: VerifyResult::PolicyFail,
            transaction: future_tx,
            relay: false,
            classified_witnesses: None,
            precheck_height: Some(1),
        },
        Some(crate::blockchain::RelayReply::Oneshot(reply_tx)),
    );
    assert_eq!(reply_rx.await.unwrap().result, VerifyResult::AlreadyInPool);

    system.shutdown().await.unwrap();
}
