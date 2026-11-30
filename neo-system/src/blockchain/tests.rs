//
// tests.rs - Unit tests for Blockchain actor
//

#![allow(clippy::module_inception)]

use super::*;

mod tests {
    use super::{
        Blockchain, ImportDisposition, InventoryCacheKey, InventoryPayload,
        MAX_REVERIFY_INVENTORY_CACHE, STATE_SERVICE_CATEGORY, StateRoot, VerifyResult,
        classify_import_block,
    };
    use crate::NeoSystem;
    use crate::events::handlers::CoreResult;
    use crate::i_event_handlers::CommittingHandler;
    use crate::network::p2p::get_sign_data_vec;
    use crate::network::p2p::payloads::extensible_payload::ExtensiblePayload;
    use crate::network::p2p::payloads::{
        InventoryType, block::Block as PayloadBlock, header::Header, transaction::Transaction,
    };
    use crate::state_service::StateServiceSettings;
    use neo_io_crate::BinaryWriter;
    use neo_io_crate::Serializable;
    use neo_ledger::{LedgerContext, MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT};
    use neo_native_contracts::fungible_token::{PREFIX_ACCOUNT, PREFIX_TOTAL_SUPPLY};
    use neo_native_contracts::gas_token::GasToken;
    use neo_native_contracts::{
        AccountState, NativeContract, Role, role_management::RoleManagement,
    };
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

    fn test_state_service_settings(network: u32) -> StateServiceSettings {
        // `StateServiceSettings` lost its `Default` impl during the neo-core
        // decomposition; construct the defaults the old `Default` provided.
        StateServiceSettings {
            full_state: true,
            path: String::new(),
            network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: crate::state_service::UnhandledExceptionPolicy::Ignore,
        }
    }

    struct FailOnceCommittingHandler {
        failed: AtomicBool,
    }

    impl CommittingHandler for FailOnceCommittingHandler {
        fn blockchain_committing_handler(
            &self,
            _system: &dyn Any,
            _block: &neo_protocol::execution::Block,
            _snapshot: &neo_storage::persistence::PersistenceDataCache,
            _application_executed_list: &[neo_protocol::execution::ApplicationExecuted],
        ) {
        }

        fn try_blockchain_committing_handler(
            &self,
            _system: &dyn Any,
            _block: &neo_protocol::execution::Block,
            _snapshot: &neo_storage::persistence::PersistenceDataCache,
            _application_executed_list: &[neo_protocol::execution::ApplicationExecuted],
        ) -> CoreResult<()> {
            if !self.failed.swap(true, Ordering::SeqCst) {
                return Err(CoreError::system("injected blockchain committing failure").into());
            }
            Ok(())
        }
    }

    fn sign_extensible_payload(
        payload: &mut ExtensiblePayload,
        keypair: &KeyPair,
        settings: &ProtocolSettings,
    ) {
        let mut payload_for_hash = payload.clone();
        let hash = payload_for_hash.hash();
        let mut sign_data = Vec::with_capacity(4 + 32);
        sign_data.extend_from_slice(&settings.network.to_le_bytes());
        sign_data.extend_from_slice(&hash.to_array());
        let signature = keypair.sign(&sign_data).expect("sign payload");

        let mut invocation = Vec::with_capacity(signature.len() + 2);
        invocation.push(OpCode::PUSHDATA1.byte());
        invocation.push(signature.len() as u8);
        invocation.extend_from_slice(&signature);
        payload.witness =
            PayloadWitness::new_with_scripts(invocation, keypair.get_verification_script());
    }

    fn build_signed_transaction(settings: &ProtocolSettings, keypair: &KeyPair) -> Transaction {
        build_signed_transaction_with_attrs(settings, keypair, 1, Vec::new())
    }

    fn transaction_with_oversized_script() -> Transaction {
        let mut tx = Transaction::new();
        tx.set_network_fee(1_0000_0000);
        tx.set_system_fee(30);
        tx.set_valid_until_block(1);
        tx.set_script(vec![OpCode::NOP.byte(); u16::MAX as usize + 1]);
        tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::NONE)]);
        tx.set_attributes(Vec::new());
        tx.set_witnesses(vec![Witness::empty()]);
        tx
    }

    fn build_signed_transaction_with_attrs(
        settings: &ProtocolSettings,
        keypair: &KeyPair,
        valid_until_block: u32,
        attributes: Vec<TransactionAttribute>,
    ) -> Transaction {
        let mut tx = Transaction::new();
        tx.set_network_fee(1_0000_0000);
        tx.set_system_fee(30);
        tx.set_valid_until_block(valid_until_block);
        tx.set_script(vec![OpCode::PUSH1.byte()]);
        tx.set_signers(vec![Signer::new(
            keypair.get_script_hash(),
            WitnessScope::GLOBAL,
        )]);
        tx.set_attributes(attributes);

        let sign_data = get_sign_data_vec(&tx, settings.network).expect("sign data");
        let signature = keypair.sign(&sign_data).expect("sign");
        let mut invocation = Vec::with_capacity(signature.len() + 2);
        invocation.push(OpCode::PUSHDATA1.byte());
        invocation.push(signature.len() as u8);
        invocation.extend_from_slice(&signature);
        tx.set_witnesses(vec![Witness::new_with_scripts(
            invocation,
            keypair.get_verification_script(),
        )]);
        tx
    }

    fn seed_gas_balance(store: &mut StoreCache, account: UInt160, amount: i64) {
        let key = StorageKey::create_with_uint160(GasToken::new().id(), PREFIX_ACCOUNT, &account);
        let state = AccountState::with_balance(BigInt::from(amount));
        let bytes = BinarySerializer::serialize_stack_value(
            &state.to_stack_value(),
            &ExecutionEngineLimits::default(),
        )
        .expect("serialize account state");
        store
            .data_cache()
            .update(key, StorageItem::from_bytes(bytes));
        store.commit();
    }

    fn seed_gas_total_supply(store: &mut StoreCache, amount: u64) {
        let key = StorageKey::create(GasToken::new().id(), PREFIX_TOTAL_SUPPLY);
        let bytes = BigInt::from(amount).to_signed_bytes_le();
        store
            .data_cache()
            .update(key, StorageItem::from_bytes(bytes));
        store.commit();
    }

    fn test_blockchain() -> Blockchain {
        Blockchain::new(Arc::new(LedgerContext::default()))
    }

    fn inventory_cache_key(index: u32) -> InventoryCacheKey {
        let mut bytes = [0u8; 32];
        bytes[..4].copy_from_slice(&index.to_le_bytes());
        InventoryCacheKey {
            inventory_type: InventoryType::Transaction,
            payload_hash: UInt256::from_bytes(&bytes).expect("test hash"),
        }
    }

    fn raw_payload_bytes(index: u32) -> Vec<u8> {
        index.to_le_bytes().to_vec()
    }

    fn raw_inventory_payload(index: u32) -> InventoryPayload {
        InventoryPayload::Raw(InventoryType::Transaction, raw_payload_bytes(index))
    }

    async fn cached_raw_bytes(blockchain: &Blockchain, key: &InventoryCacheKey) -> Option<Vec<u8>> {
        match blockchain.inventory_cache_get(key).await {
            Some(InventoryPayload::Raw(_, bytes)) => Some(bytes),
            Some(payload) => panic!("unexpected cached payload: {payload:?}"),
            None => None,
        }
    }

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

        let height: u32 = 5;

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

        // Send to blockchain actor
        let blockchain = system.blockchain_actor();
        blockchain
            .tell(BlockchainCommand::Reverify(reverify))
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

        let mut block = neo_protocol::execution::Block::default();
        block.header.index = 1;
        block.header.previous_hash = UInt256::zero();
        block.header.merkle_root = UInt256::zero();
        block.header.next_consensus = UInt160::zero();
        block.header.timestamp = 1;
        block.header.witnesses = vec![Witness::new()];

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
        use neo_ledger::PersistCompleted;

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

        let mut block = neo_protocol::execution::Block::default();
        block.header.index = 1;
        block.header.previous_hash = UInt256::zero();
        block.header.merkle_root = UInt256::zero();
        block.header.next_consensus = UInt160::zero();
        block.header.timestamp = 1;
        block.header.witnesses = vec![Witness::new()];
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
    async fn refused_transaction_is_remembered_until_a_block_is_persisted() {
        use crate::blockchain::BlockchainCommand;
        use neo_ledger::PersistCompleted;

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

        let mut block = neo_protocol::execution::Block::default();
        block.header.index = 1;
        block.header.previous_hash = UInt256::zero();
        block.header.merkle_root = UInt256::zero();
        block.header.next_consensus = UInt160::zero();
        block.header.timestamp = 1;
        block.header.witnesses = vec![Witness::new()];
        system.persist_block(block.clone()).expect("persist block");
        system
            .blockchain_actor()
            .tell(BlockchainCommand::PersistCompleted(PersistCompleted {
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

    /// A future-height block that passes body integrity is parked in the
    /// unverified cache (`UnableToVerify`); one that fails it is `Invalid`.
    async fn ingress_verdict_for_future_block(transactions: Vec<Transaction>) -> VerifyResult {
        let settings = ProtocolSettings::default();
        let system = NeoSystem::new(settings, None, None).expect("neo system");
        let mut payload = PayloadBlock::new();
        payload.header.set_index(5);
        payload.header.witness = Witness::new();
        payload.transactions = transactions;
        payload.rebuild_merkle_root();

        let mut blockchain = Blockchain::new(system.ledger_context());
        blockchain.system_context = Some(system.context());
        blockchain
            .on_new_block(
                Arc::new(neo_protocol::execution::Block::from(&payload)),
                true,
            )
            .await
    }

    fn distinct_transactions(count: u32, script_len: usize) -> Vec<Transaction> {
        (0..count)
            .map(|nonce| {
                let mut tx = Transaction::new();
                tx.set_nonce(nonce);
                tx.set_script(vec![OpCode::NOP.byte(); script_len]);
                tx
            })
            .collect()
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
    async fn mempool_inventory_lists_the_pools_verified_and_unverified_hashes() {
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
        // in the unverified set; they stay part of the answer.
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
        assert_eq!(context.mempool_transaction_hashes(), vec![hash]);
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
}
