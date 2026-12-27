use super::*;
use crate::events::handlers::{CommittingHandler, WalletChangedHandler};
use neo_execution::contract::Contract;
use neo_execution::ledger_contract::LedgerContract;
use neo_p2p::p2p::ChannelsConfig;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::Block as LedgerBlock;
use neo_protocol::payloads::Header as LedgerBlockHeader;
use neo_protocol::witness::Witness as PayloadWitness;
use neo_protocol::witness::Witness;
use neo_storage::persistence::StoreCache;
use neo_storage::persistence::providers::memory_store::MemoryStore;
use neo_storage::persistence::store::Store;
use neo_wallets::WalletProvider;
use neo_wallets::key_pair::KeyPair;
use neo_wallets::{Version, Wallet, WalletAccount, WalletError, WalletResult};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use tokio::time::{Duration, sleep, timeout};

#[tokio::test]
async fn released_hash_lease_can_be_requested_again_before_another_block() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("start system");
    let mut tx = neo_protocol::payloads::Transaction::new();
    tx.set_script(vec![0x40]);
    let hash = tx.hash();
    let dimension = crate::mempool::BlacklistDimension::TxHash(hash);
    assert!(system.mempool().lock().insert_unverified(tx));
    let entry = system.blacklist_and_evict(dimension, 5000, "review", "test", false, 1000);
    assert_eq!(entry.evicted_count, 1);
    assert!(system.tx_firewall().is_tx_hash_blacklisted(&hash, 5999));
    assert!(!system.tx_firewall().is_tx_hash_blacklisted(&hash, 6000));
    assert!(!system.is_recently_rejected(&hash));
    system.shutdown().await.expect("shutdown");
}

fn test_chain(length: u32) -> Vec<LedgerBlock> {
    let mut previous_hash = UInt256::zero();
    (0..length)
        .map(|index| {
            let header = LedgerBlockHeader::from_parts(
                0,
                previous_hash,
                UInt256::zero(),
                u64::from(index),
                u64::from(index),
                index,
                0,
                UInt160::zero(),
                Witness::new(),
                None,
            );
            let block = LedgerBlock::from_parts(header, Vec::new());
            previous_hash = block.hash();
            block
        })
        .collect()
}

#[derive(Clone)]
struct SharedMemoryStoreProvider {
    store: Arc<MemoryStore>,
    requested_paths: Arc<Mutex<Vec<String>>>,
}

impl StoreProvider for SharedMemoryStoreProvider {
    fn name(&self) -> &str {
        "SharedMemoryProbe"
    }

    fn get_store(&self, path: &str) -> neo_storage::error::StorageResult<Arc<dyn Store>> {
        self.requested_paths.lock().push(path.to_string());
        Ok(self.store.clone())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn neo_system_persists_genesis_through_the_supplied_provider() {
    let shared_store = Arc::new(MemoryStore::new());
    let requested_paths = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(SharedMemoryStoreProvider {
        store: Arc::clone(&shared_store),
        requested_paths: Arc::clone(&requested_paths),
    });
    let system = NeoSystem::new(
        ProtocolSettings::default(),
        Some(provider),
        Some("t11-explicit-provider-path".to_string()),
    )
    .expect("system to start with the supplied provider");

    assert_eq!(
        requested_paths.lock().as_slice(),
        ["t11-explicit-provider-path"]
    );
    let cache = StoreCache::new_from_snapshot(shared_store.snapshot());
    assert!(LedgerContract::new().contains_block(&cache, &system.genesis_block().hash()));
    assert_eq!(system.current_block_index(), 0);

    system.shutdown().await.expect("shutdown succeeds");
}

#[test]
fn hydrate_ledger_from_empty_store_is_noop() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let store_cache = StoreCache::new_from_store(store, true);
    let ledger = Arc::new(LedgerContext::default());
    let header_cache = Arc::new(HeaderCache::new());

    neo_execution::ledger::hydrate_ledger(&store_cache, &ledger, &header_cache)
        .expect("empty store is valid");

    assert_eq!(ledger.current_height(), 0);
    assert_eq!(header_cache.count(), 0);
}

#[tokio::test]
async fn traceable_blocks_follow_the_pinned_echidna_tip_across_new_commits() {
    use neo_execution::NativeContract;
    use neo_protocol::Hardfork;
    use neo_storage::{StorageItem, StorageKey};
    let mut settings = ProtocolSettings::default();
    settings.hardforks.insert(Hardfork::HfEchidna, 2);
    let fallback = settings.max_traceable_blocks;
    let system = NeoSystem::new(settings, None, None).unwrap();
    let mut empty = StoreCache::new_from_snapshot(MemoryStore::new().snapshot());
    let ledger = LedgerContract::new();
    // Before genesis, the ledger deliberately exposes height zero. A store
    // with genesis must have a decodable current-block pointer.
    assert_eq!(system.max_traceable_blocks_at(&empty).unwrap(), fallback);
    ledger
        .store_block_state(empty.data_cache(), &system.genesis_block(), &[])
        .unwrap();
    assert!(system.max_traceable_blocks_at(&empty).is_err());
    empty.update(
        StorageKey::create(
            ledger.id(),
            neo_execution::native::ledger_contract::PREFIX_CURRENT_BLOCK,
        ),
        StorageItem::from_bytes(vec![0xff]),
    );
    assert!(system.max_traceable_blocks_at(&empty).is_err());
    let mut views = Vec::new();
    for block in test_chain(4).into_iter().skip(1) {
        let height = block.index();
        let mut update = system.context().store_snapshot_cache();
        ledger
            .set_current_block_state(update.data_cache(), &block.hash(), height)
            .unwrap();
        let value = 6_000 + height;
        // PolicyContract.Prefix_MaxTraceableBlocks
        update.update(
            StorageKey::create(PolicyContract::ID, 23),
            StorageItem::from_bytes(value.to_le_bytes().to_vec()),
        );
        update.try_commit().unwrap();
        let expected = if height < 2 { fallback } else { value };
        assert_eq!(system.max_traceable_blocks().unwrap(), expected);
        let view = system.context().try_read_snapshot_cache().unwrap();
        assert!(view.data_cache().detached_pinned_read().is_some());
        views.push((view, height, expected));
    }
    for (view, height, expected) in views {
        assert_eq!(ledger.current_index(&view).unwrap(), height);
        assert_eq!(system.max_traceable_blocks_at(&view).unwrap(), expected);
    }
    system.shutdown().await.unwrap();
}

#[test]
fn hydrate_ledger_restores_height_and_headers() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut store_cache = StoreCache::new_from_store(store, false);
    let blocks = test_chain(2);
    let ledger_contract = LedgerContract::new();
    for block in &blocks {
        ledger_contract
            .store_block_state(store_cache.data_cache(), block, &[])
            .expect("store block through the canonical writer");
    }
    let tip = &blocks[1];
    ledger_contract
        .set_current_block_state(store_cache.data_cache(), &tip.hash(), tip.index())
        .expect("store current block pointer");
    store_cache.commit();

    let ledger = Arc::new(LedgerContext::default());
    let header_cache = Arc::new(HeaderCache::new());
    neo_execution::ledger::hydrate_ledger(&store_cache, &ledger, &header_cache)
        .expect("hydrate complete chain");

    assert_eq!(ledger.current_height(), 1);
    assert_eq!(header_cache.count(), 2);
    assert_eq!(ledger.block_hash_at(1), Some(tip.hash()));
    assert_eq!(ledger.block_hash_at(0), Some(blocks[0].hash()));
}

fn sample_u256(byte: u8) -> UInt256 {
    UInt256::from_bytes(&[byte; 32]).expect("uint256 from bytes")
}

fn sample_u160(byte: u8) -> UInt160 {
    UInt160::from_bytes(&[byte; 20]).expect("uint160 from bytes")
}

fn sample_ledger_header() -> LedgerBlockHeader {
    let witness = neo_protocol::witness::Witness::new_with_scripts(vec![1, 2, 3], vec![4, 5, 6]);
    LedgerBlockHeader::from_parts(
        1,
        sample_u256(1),
        sample_u256(2),
        42,
        7,
        10,
        3,
        sample_u160(5),
        witness,
        None,
    )
}

#[test]
fn unified_header_preserves_fields() {
    let header = sample_ledger_header();

    assert_eq!(header.version(), 1);
    assert_eq!(header.prev_hash(), &sample_u256(1));
    assert_eq!(header.merkle_root(), &sample_u256(2));
    assert_eq!(header.timestamp(), 42);
    assert_eq!(header.nonce(), 7);
    assert_eq!(header.index(), 10);
    assert_eq!(header.primary_index(), 3);
    assert_eq!(header.next_consensus(), &sample_u160(5));

    let expected_witness = PayloadWitness::new_with_scripts(vec![1, 2, 3], vec![4, 5, 6]);
    assert_eq!(
        header.witness.invocation_script(),
        expected_witness.invocation_script()
    );
    assert_eq!(
        header.witness.verification_script(),
        expected_witness.verification_script()
    );
}

#[test]
fn unified_block_preserves_transactions() {
    let header = sample_ledger_header();
    let txs = Vec::new();
    let block = LedgerBlock::from_parts(header, txs.clone());
    assert_eq!(block.transactions.len(), txs.len());
    assert_eq!(block.header.index(), 10);
}

#[derive(Default)]
struct EventProbe {
    wallet_changes: AtomicUsize,
}

impl EventProbe {
    fn wallet_changes(&self) -> usize {
        self.wallet_changes.load(Ordering::Relaxed)
    }
}

impl WalletChangedHandler for EventProbe {
    fn wallet_provider_wallet_changed_handler(&self, _wallet: Option<Arc<dyn Wallet>>) {
        let _ = _wallet;
        self.wallet_changes.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct DummyWallet {
    version: Version,
}

impl Wallet for DummyWallet {
    fn name(&self) -> &str {
        "dummy"
    }

    fn path(&self) -> Option<&str> {
        None
    }

    fn version(&self) -> &Version {
        &self.version
    }

    fn change_password(&self, _old_password: &str, _new_password: &str) -> WalletResult<bool> {
        Ok(false)
    }

    fn contains(&self, _script_hash: &UInt160) -> bool {
        false
    }

    fn create_account(&self, _private_key: &[u8]) -> WalletResult<Arc<dyn WalletAccount>> {
        Err(WalletError::Other("not implemented".to_string()))
    }

    fn create_account_with_contract(
        &self,
        _contract: Contract,
        _key_pair: Option<KeyPair>,
    ) -> WalletResult<Arc<dyn WalletAccount>> {
        Err(WalletError::Other("not implemented".to_string()))
    }

    fn create_account_watch_only(
        &self,
        _script_hash: UInt160,
    ) -> WalletResult<Arc<dyn WalletAccount>> {
        Err(WalletError::Other("not implemented".to_string()))
    }

    fn delete_account(&self, _script_hash: &UInt160) -> WalletResult<bool> {
        Ok(false)
    }

    fn export(&self, _path: &str, _password: &str) -> WalletResult<()> {
        Err(WalletError::Other("not implemented".to_string()))
    }

    fn get_account(&self, _script_hash: &UInt160) -> Option<Arc<dyn WalletAccount>> {
        None
    }

    fn get_accounts(&self) -> Vec<Arc<dyn WalletAccount>> {
        Vec::new()
    }

    fn import_wif(&self, _wif: &str) -> WalletResult<Arc<dyn WalletAccount>> {
        Err(WalletError::Other("not implemented".to_string()))
    }

    fn import_nep2(
        &self,
        _nep2_key: &str,
        _password: &str,
    ) -> WalletResult<Arc<dyn WalletAccount>> {
        Err(WalletError::Other("not implemented".to_string()))
    }

    fn get_default_account(&self) -> Option<Arc<dyn WalletAccount>> {
        None
    }

    fn set_default_account(&self, _script_hash: &UInt160) -> WalletResult<()> {
        Ok(())
    }

    fn sign(&self, _data: &[u8], _script_hash: &UInt160) -> WalletResult<Vec<u8>> {
        Err(WalletError::Other("not implemented".to_string()))
    }

    fn unlock(&self, _password: &str) -> WalletResult<bool> {
        Ok(true)
    }

    fn lock(&self) {}

    fn verify_password(&self, _password: &str) -> WalletResult<bool> {
        Ok(true)
    }

    fn save(&self) -> WalletResult<()> {
        Ok(())
    }
}

struct TestWalletProvider {
    receiver: Mutex<Option<mpsc::Receiver<Option<Arc<dyn Wallet>>>>>,
}

impl TestWalletProvider {
    fn new() -> (Arc<Self>, mpsc::Sender<Option<Arc<dyn Wallet>>>) {
        let (tx, rx) = mpsc::channel();
        let provider = Arc::new(Self {
            receiver: Mutex::new(Some(rx)),
        });
        (provider, tx)
    }
}

impl WalletProvider for TestWalletProvider {
    fn wallet_changed(&self) -> mpsc::Receiver<Option<Arc<dyn Wallet>>> {
        self.receiver
            .lock()
            .take()
            .expect("wallet changed receiver already taken")
    }

    fn get_wallet(&self) -> Option<Arc<dyn Wallet>> {
        None
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn local_node_defaults_match_csharp() {
    let mut settings = ProtocolSettings::default();
    settings.seed_list.clear();
    let system = NeoSystem::new(settings, None, None).expect("system to start");

    let config = ChannelsConfig {
        min_desired_connections: 0,
        max_connections: 0,
        ..Default::default()
    };

    system.start_node(config).expect("start local node");
    sleep(Duration::from_millis(50)).await;

    let snapshot = system
        .local_node_state()
        .await
        .expect("local node snapshot");
    assert_eq!(snapshot.port(), 0);
    assert_eq!(snapshot.connected_peers_count(), 0);
    assert!(snapshot.remote_nodes().is_empty());
    assert!(system.peers().await.expect("peer query").is_empty());
    assert_eq!(system.unconnected_count().await.expect("unconnected"), 0);

    let _ = system.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn add_unconnected_peers_tracks_queue() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system to start");

    let endpoints: Vec<SocketAddr> = vec![
        "127.0.0.1:20000".parse().unwrap(),
        "127.0.0.1:20001".parse().unwrap(),
    ];

    system
        .add_unconnected_peers(endpoints.clone())
        .expect("enqueue peers");

    let count = system.unconnected_count().await.expect("unconnected count");
    assert_eq!(count, endpoints.len());

    let mut returned = system.unconnected_peers().await.expect("unconnected peers");
    returned.sort();

    let mut expected = endpoints;
    expected.sort();
    assert_eq!(returned, expected);

    let _ = system.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn wallet_changed_handlers_receive_events() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system to start");
    let handler = Arc::new(EventProbe::default());
    system
        .register_wallet_changed_handler(handler.clone())
        .expect("register wallet handler");

    let (provider, tx) = TestWalletProvider::new();
    system
        .attach_wallet_provider(provider)
        .expect("attach wallet provider");

    tx.send(Some(Arc::new(DummyWallet::default()) as Arc<dyn Wallet>))
        .expect("send wallet");

    timeout(Duration::from_secs(1), async {
        while handler.wallet_changes() == 0 {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("wallet handler triggered");
}

#[tokio::test(flavor = "multi_thread")]
async fn local_node_actor_tracks_peers() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system to start");
    let endpoint: SocketAddr = "127.0.0.1:20333".parse().unwrap();

    system
        .add_peer(endpoint, Some(20333), 0, 0, 0)
        .expect("add peer should succeed");

    assert_eq!(system.peer_count().await.unwrap(), 1);
    let peers = system.peers().await.unwrap();
    assert_eq!(peers, vec![endpoint]);

    let snapshots = system.remote_node_snapshots().await.unwrap();
    assert_eq!(snapshots.len(), 1);

    assert!(system.remove_peer(endpoint).await.unwrap());
    assert_eq!(system.peer_count().await.unwrap(), 0);

    system.shutdown().await.expect("shutdown succeeds");
}

struct GenesisIndexCapture {
    seen: Arc<AtomicU32>,
}

impl CommittingHandler for GenesisIndexCapture {
    fn blockchain_committing_handler(
        &self,
        _system: Option<&NeoSystem>,
        block: &neo_protocol::payloads::Block,
        _snapshot: &neo_storage::persistence::PersistenceDataCache,
        _executed: &[neo_execution::ledger::ApplicationExecuted],
    ) {
        self.seen.store(block.index(), Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deferred_genesis_persist_notifies_handlers_registered_after_new() {
    let system = NeoSystem::new_with_state_service_deferring_genesis(
        ProtocolSettings::default(),
        None,
        None,
        None,
    )
    .expect("system to start");
    let seen = Arc::new(AtomicU32::new(u32::MAX));
    system
        .register_committing_handler(Arc::new(GenesisIndexCapture {
            seen: Arc::clone(&seen),
        }))
        .expect("register handler");

    system.persist_genesis_if_absent().expect("persist genesis");

    assert_eq!(seen.load(Ordering::SeqCst), 0);
    assert_eq!(system.current_block_index(), 0);
    system.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test(flavor = "multi_thread")]
async fn genesis_persist_never_replaces_the_block_zero_of_another_network() {
    let other_network = ProtocolSettings::testnet();
    let settings = ProtocolSettings::mainnet();
    let foreign = neo_execution::ledger::create_genesis_block(&other_network).hash();
    let shared_store = Arc::new(MemoryStore::new());

    // The store holds the complete block 0 of another network, as a data
    // directory copied from one does.
    {
        let block = neo_execution::ledger::create_genesis_block(&other_network);
        let mut store_cache =
            StoreCache::new_from_store(Arc::clone(&shared_store) as Arc<dyn Store>, false);
        let ledger_contract = LedgerContract::new();
        ledger_contract
            .store_block_state(store_cache.data_cache(), &block, &[])
            .expect("store the block 0 of another network");
        ledger_contract
            .set_current_block_state(store_cache.data_cache(), &foreign, 0)
            .expect("store the current block pointer");
        store_cache.commit();
    }
    let provider = Arc::new(SharedMemoryStoreProvider {
        store: Arc::clone(&shared_store),
        requested_paths: Arc::new(Mutex::new(Vec::new())),
    });

    // `NeoSystem::new` persists genesis itself, so the refusal surfaces there.
    let Err(err) = NeoSystem::new(
        settings.clone(),
        Some(provider),
        Some("t71-foreign-network-store".to_string()),
    ) else {
        panic!("a store of another network must be refused")
    };
    let message = err.to_string();
    assert!(
        message.contains(&foreign.to_string()) && message.contains("another network"),
        "the error must name the stored block 0: {message}"
    );

    let cache = StoreCache::new_from_snapshot(shared_store.snapshot());
    let ledger_contract = LedgerContract::new();
    assert_eq!(
        ledger_contract
            .get_block_hash_by_index(&cache, 0)
            .expect("block hash at index 0"),
        Some(foreign),
        "the stored block 0 must be left as it was"
    );
    let genesis = neo_execution::ledger::create_genesis_block(&settings).hash();
    assert!(
        !ledger_contract.contains_block(&cache, &genesis),
        "no genesis block may be written over a foreign chain"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn headers_from_index_checks_current_index_then_header_cache_and_trimmed_store() {
    use neo_protocol::payloads::{Block as PayloadBlock, Header as PayloadHeader, Witness};

    let settings = ProtocolSettings::testnet();
    let system = NeoSystem::new(settings, None, None).expect("NeoSystem::new");
    let genesis_hash = system.genesis_block().hash();

    let make_header = |index: u32, prev_hash: UInt256| -> (PayloadBlock, PayloadHeader, UInt256) {
        let mut header = PayloadHeader::new();
        header.set_index(index);
        header.set_prev_hash(prev_hash);
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(u64::from(index) * 1_000);
        header.witness = Witness::new();
        let mut block = PayloadBlock::new();
        block.header = header.clone();
        let hash = block.hash();
        (block, header, hash)
    };

    let (block1, _h1, hash1) = make_header(1, genesis_hash);
    let (_block2, h2, hash2) = make_header(2, hash1);
    let (_block3, h3, _hash3) = make_header(3, hash2);

    system.persist_block(block1).expect("persist block 1");
    assert_eq!(system.current_block_index(), 1);

    let context = system.context();
    assert!(context.header_cache().add(h2));
    assert!(context.header_cache().add(h3));

    assert!(
        context.headers_from_index(2, 5).is_empty(),
        "requests starting above current_index must return empty"
    );

    let headers = context.headers_from_index(0, 5);
    let indices: Vec<u32> = headers.iter().map(PayloadHeader::index).collect();
    assert_eq!(indices, vec![0, 1, 2, 3]);
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_block_batch_matches_single_block_state_and_mpt_roots() {
    assert_mixed_batch_matches_single(8);
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_block_batch_16_mixed_blocks_with_pooled_engine_matches_single() {
    assert_mixed_batch_matches_single(16);
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_block_batch_64_mixed_blocks_matches_single_block_state_and_mpt_roots() {
    let tx_heights = [5u32, 22, 43];
    assert_mixed_batch_parity(64, false, true, &tx_heights);
    assert_mixed_batch_parity(64, true, true, &tx_heights);
    assert_mixed_batch_parity(64, true, false, &tx_heights);
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_block_batch_64_empty_blocks_with_state_service_matches_single_and_current_block() {
    assert_mixed_batch_parity(64, true, true, &[]);
    assert_mixed_batch_parity(64, true, false, &[]);
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_block_batch_committee_refresh_with_active_voters_matches_single() {
    use neo_execution::{NativeContract, NeoToken};
    use neo_protocol::payloads::{Block as PayloadBlock, Header as PayloadHeader, Witness};
    use neo_storage::persistence::{SeekDirection, StoreTransaction};
    use neo_storage::{StorageItem, StorageKey};
    use neo_vm::{BinarySerializer, ExecutionEngineLimits, StackValue};

    let settings = ProtocolSettings::testnet();
    let state_settings = crate::state_service::StateServiceSettings {
        full_state: true,
        path: String::new(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: crate::state_service::UnhandledExceptionPolicy::StopPlugin,
    };
    let single_system = NeoSystem::new_with_state_service(
        settings.clone(),
        None,
        None,
        Some(state_settings.clone()),
    )
    .expect("single system");
    let batch_system =
        NeoSystem::new_with_state_service(settings.clone(), None, None, Some(state_settings))
            .expect("batch system");

    let candidate_pk = settings.standby_committee[0].clone();
    let votes_le = 30_000_000i32.to_le_bytes().to_vec();
    let candidate_bytes = BinarySerializer::serialize_stack_value(
        &StackValue::Struct(vec![
            StackValue::Boolean(true),
            StackValue::BigInteger(votes_le.clone()),
        ]),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize candidate state");
    let voters_key = StorageKey::create(NeoToken::new().id(), 1);
    let candidate_key =
        StorageKey::create_with_bytes(NeoToken::new().id(), 33, candidate_pk.as_bytes());

    for system in [&single_system, &batch_system] {
        let mut tx = StoreTransaction::from_store(system.store(), false);
        tx.cache_mut().update(
            voters_key.clone(),
            StorageItem::from_bytes(votes_le.clone()),
        );
        tx.cache_mut().update(
            candidate_key.clone(),
            StorageItem::from_bytes(candidate_bytes.clone()),
        );
        tx.commit().expect("seed candidate & voters");
    }

    let block_count = 48u32;
    let mut prev_hash = single_system.genesis_block().hash();
    let mut blocks = Vec::with_capacity(block_count as usize);
    for height in 1..=block_count {
        let mut header = PayloadHeader::new();
        header.set_index(height);
        header.set_prev_hash(prev_hash);
        header.set_timestamp(1_700_000_000_000 + u64::from(height) * 15_000);
        header.witness = Witness::new();
        let mut block = PayloadBlock {
            header,
            transactions: Vec::new(),
        };
        block.rebuild_merkle_root();
        prev_hash = block.hash();
        blocks.push((block).clone());
    }

    for block in blocks.clone() {
        single_system
            .persist_block(block)
            .expect("persist single block");
    }
    batch_system
        .persist_block_batch(blocks)
        .expect("persist batch blocks");

    let single_entries: Vec<(Vec<u8>, Vec<u8>)> = single_system
        .store()
        .find(None, SeekDirection::Forward)
        .map(|(k, v)| (k.to_array(), v.to_value()))
        .collect();
    let batch_entries: Vec<(Vec<u8>, Vec<u8>)> = batch_system
        .store()
        .find(None, SeekDirection::Forward)
        .map(|(k, v)| (k.to_array(), v.to_value()))
        .collect();
    assert_eq!(batch_entries, single_entries);

    let single_handlers = single_system
        .state_commit_handlers()
        .expect("single handlers");
    let batch_handlers = batch_system
        .state_commit_handlers()
        .expect("batch handlers");
    for height in 0..=block_count {
        assert_eq!(
            batch_handlers
                .get_state_root(height)
                .expect("batch root")
                .root_hash,
            single_handlers
                .get_state_root(height)
                .expect("single root")
                .root_hash,
            "MPT root mismatch at height {height}"
        );
    }
}

fn assert_mixed_batch_matches_single(block_count: u32) {
    let tx_heights: Vec<u32> = (1..=block_count).filter(|h| h % 2 == 0).collect();
    assert_mixed_batch_parity(block_count, true, true, &tx_heights);
}

fn assert_mixed_batch_parity(
    block_count: u32,
    with_state_service: bool,
    enable_node_cache: bool,
    tx_heights: &[u32],
) {
    use neo_execution::{GasToken, NativeContract, NativeHelpers};
    use neo_primitives::{CallFlags, WitnessScope};
    use neo_protocol::payloads::{
        Block as PayloadBlock, Header as PayloadHeader, Signer, Transaction, Witness,
    };
    use neo_storage::persistence::SeekDirection;
    use neo_vm::{OpCode, ScriptBuilder};

    let settings = ProtocolSettings::testnet();
    let bft = NativeHelpers::get_bft_address(&settings.standby_validators());
    let recipient = UInt160::from_bytes(&[0x55; 20]).unwrap();
    let gas_hash = GasToken::new().hash();

    let (single_system, batch_system) = if with_state_service {
        let state_settings = crate::state_service::StateServiceSettings {
            full_state: true,
            path: String::new(),
            network: settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: crate::state_service::UnhandledExceptionPolicy::StopPlugin,
        };
        let s = NeoSystem::new_with_state_service(
            settings.clone(),
            None,
            None,
            Some(state_settings.clone()),
        )
        .expect("single system");
        let b = NeoSystem::new_with_state_service(settings, None, None, Some(state_settings))
            .expect("batch system");
        s.state_commit_handlers()
            .expect("single handlers")
            .set_node_cache_enabled(enable_node_cache);
        b.state_commit_handlers()
            .expect("batch handlers")
            .set_node_cache_enabled(enable_node_cache);
        (s, b)
    } else {
        (
            NeoSystem::new(settings.clone(), None, None).expect("single system"),
            NeoSystem::new(settings, None, None).expect("batch system"),
        )
    };

    let mut prev_hash = single_system.genesis_block().hash();
    let mut blocks = Vec::with_capacity(block_count as usize);
    for height in 1..=block_count {
        let mut txs = Vec::new();
        if tx_heights.contains(&height) {
            let mut builder = ScriptBuilder::new();
            builder.emit_opcode(OpCode::PUSHNULL);
            builder.emit_push_int(1_000_000);
            builder.emit_push(&recipient.to_bytes());
            builder.emit_push(&bft.to_bytes());
            builder.emit_push_int(4);
            builder.emit_opcode(OpCode::PACK);
            builder.emit_push_int(CallFlags::ALL.bits() as i64);
            builder.emit_push(b"transfer");
            builder.emit_push(&gas_hash.to_bytes());
            builder
                .emit_syscall("System.Contract.Call")
                .expect("syscall");
            builder.emit_opcode(OpCode::ASSERT);

            let mut tx = Transaction::new();
            tx.set_nonce(height);
            tx.set_system_fee(50_000_000);
            tx.set_network_fee(0);
            tx.set_valid_until_block(100);
            tx.set_signers(vec![Signer::new(bft, WitnessScope::CALLED_BY_ENTRY)]);
            tx.set_witnesses(vec![Witness::new()]);
            tx.set_script(builder.to_array());
            txs.push(tx);
        }
        let mut header = PayloadHeader::new();
        header.set_index(height);
        header.set_prev_hash(prev_hash);
        header.set_timestamp(1_700_000_000_000 + u64::from(height) * 15_000);
        header.witness = Witness::new();
        let mut block = PayloadBlock {
            header,
            transactions: txs,
        };
        block.rebuild_merkle_root();
        prev_hash = block.hash();
        blocks.push((block).clone());
    }

    for block in blocks.clone() {
        single_system
            .persist_block(block)
            .expect("persist single block");
    }
    let persisted = batch_system
        .persist_block_batch(blocks)
        .expect("persist batch blocks");
    assert_eq!(persisted, block_count as usize);
    assert_eq!(batch_system.current_block_index(), block_count);

    let single_entries: Vec<(Vec<u8>, Vec<u8>)> = single_system
        .store()
        .find(None, SeekDirection::Forward)
        .map(|(k, v)| (k.to_array(), v.to_value()))
        .collect();
    let batch_entries: Vec<(Vec<u8>, Vec<u8>)> = batch_system
        .store()
        .find(None, SeekDirection::Forward)
        .map(|(k, v)| (k.to_array(), v.to_value()))
        .collect();
    assert_eq!(
        batch_entries, single_entries,
        "group-commit persist_block_batch must match single-block persistence byte-for-byte"
    );

    let single_ledger = single_system.context().ledger();
    let batch_ledger = batch_system.context().ledger();
    assert_eq!(
        batch_ledger.current_height(),
        single_ledger.current_height()
    );
    for height in 0..=block_count {
        let single_hash = single_ledger.block_hash_at(height).expect("single hash");
        assert_eq!(batch_ledger.block_hash_at(height), Some(single_hash));
        assert_eq!(
            batch_ledger.get_block(&single_hash).map(|b| b.index()),
            single_ledger.get_block(&single_hash).map(|b| b.index()),
        );
    }
    assert_eq!(
        batch_ledger
            .headers_from_index(0, (block_count + 1) as usize)
            .len(),
        single_ledger
            .headers_from_index(0, (block_count + 1) as usize)
            .len(),
    );

    if with_state_service {
        let single_handlers = single_system
            .state_commit_handlers()
            .expect("single state commit handlers");
        let batch_handlers = batch_system
            .state_commit_handlers()
            .expect("batch state commit handlers");
        for height in 0..=block_count {
            let single_root = single_handlers
                .get_state_root(height)
                .expect("single state root");
            let batch_root = batch_handlers
                .get_state_root(height)
                .expect("batch state root");
            assert_eq!(
                batch_root.root_hash, single_root.root_hash,
                "MPT state root mismatch at height {height}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn simple_tx_fast_path_single_and_batch_match_canonical_byte_for_byte() {
    use neo_execution::application_engine::ExecutionMode;
    use neo_execution::{GasToken, NativeContract, NativeHelpers, NeoToken};
    use neo_primitives::{CallFlags, WitnessScope};
    use neo_protocol::Hardfork;
    use neo_protocol::payloads::{
        Block as PayloadBlock, Header as PayloadHeader, Signer, Transaction, TransactionAttribute,
        Witness,
    };
    use neo_storage::persistence::SeekDirection;
    use neo_vm::{OpCode, ScriptBuilder, VmState};

    fn gas_transfer_script(gas_hash: UInt160, from: UInt160, to: UInt160, amount: i64) -> Vec<u8> {
        let mut builder = ScriptBuilder::new();
        builder.emit_opcode(OpCode::PUSHNULL);
        builder.emit_push_int(amount);
        builder.emit_push(&to.to_bytes());
        builder.emit_push(&from.to_bytes());
        builder.emit_push_int(4);
        builder.emit_opcode(OpCode::PACK);
        builder.emit_push_int(CallFlags::ALL.bits() as i64);
        builder.emit_push(b"transfer");
        builder.emit_push(&gas_hash.to_bytes());
        builder
            .emit_syscall("System.Contract.Call")
            .expect("syscall");
        builder.emit_opcode(OpCode::ASSERT);
        builder.to_array()
    }

    fn make_tx(
        nonce: u32,
        system_fee: i64,
        network_fee: i64,
        signers: Vec<Signer>,
        script: Vec<u8>,
        attributes: Vec<TransactionAttribute>,
    ) -> Transaction {
        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_system_fee(system_fee);
        tx.set_network_fee(network_fee);
        tx.set_valid_until_block(200);
        tx.set_signers(signers);
        tx.set_attributes(attributes);
        tx.set_witnesses(vec![Witness::new(); tx.signers().len()]);
        tx.set_script(script);
        tx
    }

    fn run_matrix(huyao_height: Option<u32>, full_state: Option<bool>) {
        let mut settings = ProtocolSettings::testnet();
        if let Some(height) = huyao_height {
            settings.hardforks.insert(Hardfork::HfFaun, 0);
            settings.hardforks.insert(Hardfork::HfHuyao, height);
        }
        let cross_activation = huyao_height == Some(21);
        let committee =
            Witness::new_with_scripts(Vec::new(), vec![OpCode::PUSHT.byte(), OpCode::RET.byte()]);
        let bft = NativeHelpers::get_bft_address(&settings.standby_validators());
        let addr1 = UInt160::from_bytes(&[0x55; 20]).unwrap();
        let addr2 = UInt160::from_bytes(&[0x66; 20]).unwrap();
        let gas_hash = GasToken::new().hash();
        let neo_hash = NeoToken::new().hash();

        let make_system = |mode: ExecutionMode| {
            let sys = if let Some(full_state) = full_state {
                let state_settings = crate::state_service::StateServiceSettings {
                    full_state,
                    path: String::new(),
                    network: settings.network,
                    auto_verify: false,
                    max_find_result_items: 100,
                    exception_policy: crate::state_service::UnhandledExceptionPolicy::StopPlugin,
                };
                NeoSystem::new_with_state_service(
                    settings.clone(),
                    None,
                    None,
                    Some(state_settings),
                )
                .expect("state system")
            } else {
                NeoSystem::new(settings.clone(), None, None).expect("system")
            };
            sys.set_execution_mode(mode);
            sys
        };

        let canonical = make_system(ExecutionMode::Canonical);
        let auto_single = make_system(ExecutionMode::Auto);
        let auto_batch = make_system(ExecutionMode::Auto);

        let block_count = 44u32;
        let mut prev_hash = canonical.genesis_block().hash();
        let mut blocks = Vec::with_capacity(block_count as usize);

        for height in 1..=block_count {
            let mut txs = Vec::new();
            let base_nonce = height * 100;
            if height == 1 {
                // Fund addr1 with exact amount for upcoming chained transfers + net_fee > 0
                txs.push(make_tx(
                    base_nonce + 1,
                    150_000_000,
                    25_000_000,
                    vec![Signer::new(bft, WitnessScope::CALLED_BY_ENTRY)],
                    gas_transfer_script(gas_hash, bft, addr1, 500_000_000),
                    vec![],
                ));
                // Trivial NOP+RET mixed into same block
                txs.push(make_tx(
                    base_nonce + 2,
                    50_000_000,
                    0,
                    vec![Signer::new(bft, WitnessScope::NONE)],
                    vec![OpCode::NOP.byte(), OpCode::NOP.byte(), OpCode::RET.byte()],
                    vec![],
                ));
            } else if height == 2 {
                // Inter-block funded chained transfers: addr1 -> addr2 (300_000_000), plus
                // same-sender intra-block chained transfers & zero-amount self/normal transfers.
                txs.push(make_tx(
                    base_nonce + 1,
                    150_000_000,
                    0,
                    vec![Signer::new(addr1, WitnessScope::GLOBAL)],
                    gas_transfer_script(gas_hash, addr1, addr2, 200_000_000),
                    vec![],
                ));
                txs.push(make_tx(
                    base_nonce + 2,
                    150_000_000,
                    0,
                    vec![Signer::new(addr1, WitnessScope::CALLED_BY_ENTRY)],
                    gas_transfer_script(gas_hash, addr1, addr2, 100_000_000),
                    vec![],
                ));
                // Self-transfer (same from/to) & zero amount
                txs.push(make_tx(
                    base_nonce + 3,
                    150_000_000,
                    0,
                    vec![Signer::new(bft, WitnessScope::CALLED_BY_ENTRY)],
                    gas_transfer_script(gas_hash, bft, bft, 42_000),
                    vec![],
                ));
                txs.push(make_tx(
                    base_nonce + 4,
                    150_000_000,
                    0,
                    vec![Signer::new(bft, WitnessScope::CALLED_BY_ENTRY)],
                    gas_transfer_script(gas_hash, bft, addr2, 0),
                    vec![],
                ));
            } else if height == 3 {
                // Exact zero-balance drain for addr2 (has 300_000_000 from block 2):
                // burns sys=150_000_000 + net=30_000_000 (180_000_000) in OnPersist, then
                // transfers remaining 120_000_000 -> balance == 0 => key deleted!
                txs.push(make_tx(
                    base_nonce + 1,
                    150_000_000,
                    30_000_000,
                    vec![Signer::new(addr2, WitnessScope::CALLED_BY_ENTRY)],
                    gas_transfer_script(gas_hash, addr2, addr1, 120_000_000),
                    vec![],
                ));
            } else if height == 25 {
                // Fallback case A: insufficient balance (faults on canonical)
                txs.push(make_tx(
                    base_nonce + 1,
                    150_000_000,
                    0,
                    vec![Signer::new(bft, WitnessScope::CALLED_BY_ENTRY)],
                    gas_transfer_script(gas_hash, addr2, bft, 999_999_999_999),
                    vec![],
                ));
            } else if height == 26 {
                // Fallback case B: contract recipient (NeoToken native hash)
                txs.push(make_tx(
                    base_nonce + 1,
                    200_000_000,
                    0,
                    vec![Signer::new(bft, WitnessScope::CALLED_BY_ENTRY)],
                    gas_transfer_script(gas_hash, bft, neo_hash, 1_000),
                    vec![],
                ));
            } else if height == 27 {
                // Keep the original empty-script fallback. The activation run
                // also reads back every transaction, so use a decodable RET.
                txs.push(make_tx(
                    base_nonce + 1,
                    150_000_000,
                    0,
                    vec![Signer::new(bft, WitnessScope::CALLED_BY_ENTRY)],
                    gas_transfer_script(gas_hash, bft, addr1, 1_000_000),
                    vec![TransactionAttribute::HighPriority],
                ));
                txs.push(make_tx(
                    base_nonce + 2,
                    50_000_000,
                    0,
                    vec![Signer::new(bft, WitnessScope::NONE)],
                    if cross_activation {
                        vec![OpCode::RET.byte()]
                    } else {
                        Vec::new()
                    },
                    vec![],
                ));
            } else {
                // Regular fast-path GasToken transfer across committee refreshes (21, 42)
                txs.push(make_tx(
                    base_nonce + 1,
                    150_000_000,
                    if height % 2 == 0 { 10_000_000 } else { 0 },
                    vec![Signer::new(bft, WitnessScope::CALLED_BY_ENTRY)],
                    gas_transfer_script(gas_hash, bft, addr1, 1_000_000),
                    vec![],
                ));
            }

            let mut header = PayloadHeader::new();
            header.set_index(height);
            header.set_prev_hash(prev_hash);
            header.set_timestamp(1_700_000_000_000 + u64::from(height) * 15_000);
            // A header can switch to v1 independently of Huyao. Include its
            // script once before activation and inherit it across the boundary.
            if cross_activation {
                header.set_next_consensus(committee.script_hash());
                if height >= 20 {
                    header.set_version(1);
                }
                if height == 20 {
                    header.witness = committee.clone();
                }
            }
            let mut block = PayloadBlock {
                header,
                transactions: txs,
            };
            block.rebuild_merkle_root();
            prev_hash = block.hash();
            blocks.push((block).clone());
        }

        if cross_activation {
            let cache = canonical.store_cache();
            let (fee_height, fee_factor) =
                neo_execution::ledger::header_witness_fee_params(cache.data_cache(), &settings)
                    .unwrap();
            let headers: Vec<_> = blocks[19..22].iter().map(|b| b.header.clone()).collect();
            let valid = neo_execution::ledger::verify_header_batch_parallel(
                Some(&blocks[18].header),
                &headers,
                &settings,
                &cache,
                None,
                fee_height,
                fee_factor,
            );
            assert_eq!(valid, [true; 3]);
        }
        let mut expected_states = Vec::new();
        for block in blocks.clone() {
            let c_receipts = canonical
                .persist_block_with_receipts_and_execution_mode(
                    block.clone(),
                    ExecutionMode::Canonical,
                )
                .expect("canonical single");
            if cross_activation {
                assert_eq!(c_receipts.len(), block.transactions.len() + 2);
                for (tx, receipt) in block.transactions.iter().zip(&c_receipts[1..]) {
                    let expected = if block.index() >= 21 {
                        receipt.vm_state
                    } else {
                        VmState::NONE
                    };
                    expected_states.push((tx.hash(), block.index(), expected));
                }
            }
            let a_receipts = auto_single
                .persist_block_with_receipts_and_execution_mode(block, ExecutionMode::Auto)
                .expect("auto single");
            assert_eq!(a_receipts.len(), c_receipts.len());
            for (idx, (a, c)) in a_receipts.iter().zip(c_receipts.iter()).enumerate() {
                assert_eq!(
                    a.vm_state, c.vm_state,
                    "receipt {idx} vm_state mismatch (huyao={huyao_height:?})"
                );
                assert_eq!(
                    a.gas_consumed, c.gas_consumed,
                    "receipt {idx} gas_consumed mismatch (huyao={huyao_height:?})"
                );
                assert_eq!(
                    a.notifications.len(),
                    c.notifications.len(),
                    "receipt {idx} notification count mismatch"
                );
                for (na, nc) in a.notifications.iter().zip(c.notifications.iter()) {
                    assert_eq!(na.script_hash, nc.script_hash);
                    assert_eq!(na.event_name, nc.event_name);
                    assert_eq!(na.state, nc.state);
                }
            }
            assert!(a_receipts.iter().all(|r| r.vm_state != VmState::NONE));
        }

        let persisted = auto_batch
            .persist_block_batch(blocks)
            .expect("auto batch persist");
        assert_eq!(persisted, block_count as usize);

        if cross_activation {
            for system in [&canonical, &auto_single, &auto_batch] {
                let ledger = LedgerContract::new();
                let snapshot = system.try_read_snapshot().unwrap();
                let last = ledger
                    .get_last_header_with_script(&snapshot)
                    .unwrap()
                    .unwrap();
                assert_eq!(last.index(), 20);
                assert_eq!(
                    last.witness.verification_script(),
                    committee.verification_script()
                );
                for (hash, index, state) in &expected_states {
                    let tx = ledger
                        .get_transaction_state(&snapshot, hash)
                        .unwrap()
                        .unwrap();
                    assert_eq!(tx.block_index(), *index);
                    assert_eq!(tx.vm_state(), *state, "height {index}");
                }
            }
        }

        assert!(
            auto_single.execution_stats().direct_transfer_count() >= 38,
            "single Auto must take direct fast path on eligible blocks"
        );
        assert!(
            auto_batch.execution_stats().direct_transfer_count() >= 38,
            "batch Auto must take direct fast path on eligible blocks"
        );

        let canonical_entries: Vec<(Vec<u8>, Vec<u8>)> = canonical
            .store()
            .find(None, SeekDirection::Forward)
            .map(|(k, v)| (k.to_array(), v.to_value()))
            .collect();
        let auto_single_entries: Vec<(Vec<u8>, Vec<u8>)> = auto_single
            .store()
            .find(None, SeekDirection::Forward)
            .map(|(k, v)| (k.to_array(), v.to_value()))
            .collect();
        let auto_batch_entries: Vec<(Vec<u8>, Vec<u8>)> = auto_batch
            .store()
            .find(None, SeekDirection::Forward)
            .map(|(k, v)| (k.to_array(), v.to_value()))
            .collect();

        assert_eq!(
            auto_single_entries, canonical_entries,
            "auto_single KV entries must match canonical byte-for-byte (huyao={huyao_height:?}, full_state={full_state:?})"
        );
        assert_eq!(
            auto_batch_entries, canonical_entries,
            "auto_batch KV entries must match canonical byte-for-byte (huyao={huyao_height:?}, full_state={full_state:?})"
        );

        if full_state.is_some() {
            let c_ss = canonical.state_commit_handlers().unwrap();
            let s_ss = auto_single.state_commit_handlers().unwrap();
            let b_ss = auto_batch.state_commit_handlers().unwrap();
            for h in 0..=block_count {
                let c_root = c_ss.get_state_root(h).unwrap().root_hash;
                assert_eq!(
                    s_ss.get_state_root(h).unwrap().root_hash,
                    c_root,
                    "auto_single MPT StateRoot mismatch at {h}"
                );
                assert_eq!(
                    b_ss.get_state_root(h).unwrap().root_hash,
                    c_root,
                    "auto_batch MPT StateRoot mismatch at {h}"
                );
            }
        }
    }

    run_matrix(None, None);
    run_matrix(None, Some(true));
    run_matrix(Some(0), None);
    run_matrix(Some(0), Some(true));
    run_matrix(Some(21), Some(true));
    run_matrix(Some(21), Some(false));
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_block_batch_async_direct_fast_path_matches_sync_roots_and_undo() {
    use neo_execution::{GasToken, NativeContract};
    use neo_primitives::{UInt160, WitnessScope};
    use neo_protocol::payloads::{
        Block as PayloadBlock, Header as PayloadHeader, Signer, Transaction, Witness,
    };
    use neo_vm::{OpCode, ScriptBuilder};

    fn run_case(full_state: bool) {
        let mut settings = ProtocolSettings::testnet();
        settings
            .hardforks
            .insert(neo_protocol::Hardfork::HfAspidochelone, 0);
        settings
            .hardforks
            .insert(neo_protocol::Hardfork::HfBasilisk, 0);
        settings
            .hardforks
            .insert(neo_protocol::Hardfork::HfCockatrice, 0);
        settings
            .hardforks
            .insert(neo_protocol::Hardfork::HfDomovoi, 0);
        settings
            .hardforks
            .insert(neo_protocol::Hardfork::HfEchidna, 0);
        settings.hardforks.insert(neo_protocol::Hardfork::HfFaun, 0);

        let state_settings = crate::state_service::StateServiceSettings {
            full_state,
            path: String::new(),
            network: settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: crate::state_service::UnhandledExceptionPolicy::StopPlugin,
        };
        let sync_sys = NeoSystem::new_with_state_service(
            settings.clone(),
            None,
            None,
            Some(state_settings.clone()),
        )
        .expect("sync system");
        let async_sys =
            NeoSystem::new_with_state_service(settings.clone(), None, None, Some(state_settings))
                .expect("async system");
        sync_sys.set_execution_mode(crate::ExecutionMode::Auto);
        async_sys.set_execution_mode(crate::ExecutionMode::Auto);
        async_sys
            .enable_async_state_root_pipeline(crate::state_service::AsyncStateRootConfig {
                full_state,
                queue_capacity: 128,
                max_batch_size: 32,
                fold_batch_roots: false,
                journal_changesets: true,
                ..Default::default()
            })
            .expect("enable async pipeline");

        let genesis = sync_sys.genesis_block();
        sync_sys.persist_genesis_if_absent().expect("sync genesis");
        async_sys
            .persist_genesis_if_absent()
            .expect("async genesis");
        async_sys
            .state_commit_handlers()
            .unwrap()
            .wait_until_height(0, std::time::Duration::from_secs(10))
            .expect("wait genesis");

        let bft_hash =
            neo_execution::NativeHelpers::get_bft_address(&settings.standby_validators());
        let recipient = UInt160::from([0x55; 20]);
        let gas_hash = GasToken::new().hash();

        let block_count = 32u32;
        let mut prev_hash = genesis.hash();
        let mut blocks = Vec::with_capacity(block_count as usize);
        for height in 1..=block_count {
            let mut txs = Vec::new();
            // Mix Empty blocks, SimpleTx GasToken.transfer blocks, and Contract-fallback blocks.
            if matches!(height, 4 | 9 | 15 | 24) {
                let mut builder = ScriptBuilder::new();
                builder.emit_opcode(OpCode::PUSHNULL);
                builder.emit_push_int(1_000_000);
                builder.emit_push(&recipient.to_bytes());
                builder.emit_push(&bft_hash.to_bytes());
                builder.emit_push_int(4);
                builder.emit_opcode(OpCode::PACK);
                builder.emit_push_int(15);
                builder.emit_push(b"transfer");
                builder.emit_push(&gas_hash.to_bytes());
                builder
                    .emit_syscall("System.Contract.Call")
                    .expect("syscall");
                builder.emit_opcode(OpCode::ASSERT);
                let mut tx = Transaction::new();
                tx.set_nonce(height);
                tx.set_system_fee(50_000_000);
                tx.set_network_fee(0);
                tx.set_valid_until_block(100);
                tx.set_signers(vec![Signer::new(bft_hash, WitnessScope::CALLED_BY_ENTRY)]);
                tx.set_witnesses(vec![Witness::new()]);
                tx.set_script(builder.to_array());
                txs.push(tx);
            } else if height == 18 {
                let mut builder = ScriptBuilder::new();
                builder.emit_push_int(1);
                builder.emit_push_int(2);
                builder.emit_opcode(OpCode::ADD);
                builder.emit_opcode(OpCode::DROP);
                let mut tx = Transaction::new();
                tx.set_nonce(height);
                tx.set_system_fee(10_000_000);
                tx.set_network_fee(0);
                tx.set_valid_until_block(100);
                tx.set_signers(vec![Signer::new(bft_hash, WitnessScope::NONE)]);
                tx.set_witnesses(vec![Witness::new()]);
                tx.set_script(builder.to_array());
                txs.push(tx);
            }
            let mut header = PayloadHeader::new();
            header.set_index(height);
            header.set_prev_hash(prev_hash);
            header.set_timestamp(1_700_000_000_000 + u64::from(height) * 15_000);
            header.witness = Witness::new();
            let mut block = PayloadBlock {
                header,
                transactions: txs,
            };
            block.rebuild_merkle_root();
            prev_hash = block.hash();
            blocks.push(block);
        }

        sync_sys
            .persist_block_batch(blocks.clone())
            .expect("sync batch");
        async_sys.persist_block_batch(blocks).expect("async batch");

        let sync_handlers = sync_sys.state_commit_handlers().unwrap();
        let async_handlers = async_sys.state_commit_handlers().unwrap();
        async_handlers
            .wait_until_height(block_count, std::time::Duration::from_secs(15))
            .expect("wait async tip");

        for h in 0..=block_count {
            let sync_root = sync_handlers.get_state_root(h).unwrap().root_hash;
            let async_root = async_handlers.get_state_root(h).unwrap().root_hash;
            assert_eq!(
                async_root, sync_root,
                "async direct fast-path root mismatch at height {h} (full_state={full_state})"
            );
        }

        if !full_state {
            let sync_tip = sync_handlers.current_root_hash().unwrap();
            let sync_h5 = sync_handlers.get_state_root(5).unwrap().root_hash;
            let async_tip = async_handlers.current_root_hash().unwrap();
            let async_h5 = async_handlers.get_state_root(5).unwrap().root_hash;
            let sync_ops = sync_handlers
                .undo_ring()
                .rollback_ops_for_root(sync_tip, sync_h5)
                .expect("sync undo ops");
            let async_ops = async_handlers
                .undo_ring()
                .rollback_ops_for_root(async_tip, async_h5)
                .expect("async undo ops");
            // Collapse rollback ops in replay order (last write wins per key) so
            // intra-block ordering differences between sorted direct-async staging
            // and PathTrie pre-image capture cannot mask any real value divergence.
            let collapse = |ops: &[(Vec<u8>, Option<Vec<u8>>)]| {
                let mut map = std::collections::BTreeMap::new();
                for (k, v) in ops {
                    map.insert(k.clone(), v.clone());
                }
                map
            };
            assert_eq!(
                collapse(&async_ops),
                collapse(&sync_ops),
                "async direct fast-path undo ops must restore the exact same pre-image per key"
            );
            assert_eq!(
                async_ops.len(),
                sync_ops.len(),
                "async direct fast-path undo ops must have identical entry count"
            );
        }
    }

    run_case(false);
    run_case(true);
}
