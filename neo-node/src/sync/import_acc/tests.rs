#![allow(dead_code, unused_imports)]
use super::checkpoint::*;
use super::env::*;
use super::logs::*;
use super::run::*;
use super::session::*;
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
#[cfg(feature = "mdbx")]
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

fn write_acc_and_index() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let temp = tempfile::tempdir().expect("temporary directory");
    let acc_path = temp.path().join("chain.0.acc");
    let index_path = temp.path().join("chain.0.acc.offsets");
    let payloads: &[&[u8]] = &[&[0x10, 0x11], &[0x20, 0x21, 0x22], &[0x30]];

    let mut offsets = Vec::new();
    {
        let mut acc = File::create(&acc_path).expect("create ACC");
        acc.write_all(&10u32.to_le_bytes()).expect("ACC start");
        acc.write_all(&3u32.to_le_bytes()).expect("ACC count");
        for payload in payloads {
            offsets.push(acc.stream_position().expect("ACC offset"));
            acc.write_all(&(payload.len() as u32).to_le_bytes())
                .expect("block length");
            acc.write_all(payload).expect("block payload");
        }
    }

    let metadata = acc_path.metadata().expect("ACC metadata");
    let modified_ns = metadata
        .modified()
        .expect("ACC modification time")
        .duration_since(std::time::UNIX_EPOCH)
        .expect("post-epoch timestamp")
        .as_nanos() as u64;
    {
        let mut index = File::create(&index_path).expect("create index");
        index.write_all(ACC_INDEX_MAGIC).expect("index magic");
        index.write_all(&10u32.to_le_bytes()).expect("index start");
        index.write_all(&3u32.to_le_bytes()).expect("index count");
        index
            .write_all(&metadata.len().to_le_bytes())
            .expect("index ACC size");
        index
            .write_all(&modified_ns.to_le_bytes())
            .expect("index ACC modification time");
        for offset in offsets {
            index
                .write_all(&offset.to_le_bytes())
                .expect("block offset");
        }
    }

    (temp, acc_path, index_path)
}

fn memory_system() -> Arc<NeoSystem> {
    NeoSystem::new(neo_protocol::ProtocolSettings::default(), None, None)
        .expect("memory-backed neo system")
}

fn hash_of(byte: u8) -> UInt256 {
    UInt256::from_bytes(&[byte; 32]).expect("32-byte hash")
}

/// Application-logs store wrapper that observes a checkpoint's durability
/// gate without changing what is stored.
///
/// Reads, snapshots and the real durable flush are delegated to the wrapped
/// store, so records land exactly where they do in production. Only the flush
/// is intercepted: it records what the logs database already held and how far
/// the durable watermark stood *before* the flush, which is what makes the
/// checkpoint ordering observable. Arming it makes the next flush fail, which
/// is how a test proves a checkpoint refuses to certify an undurable logs
/// database.
struct ObservedLogsStore {
    inner: Arc<dyn Store>,
    armed: AtomicBool,
    /// Whether the wrapped backend really implements an explicit durable
    /// flush, which decides what an unarmed flush reports.
    delegates_flush: bool,
    observations: Arc<Mutex<Vec<FlushObservation>>>,
    service: Mutex<Option<std::sync::Weak<ApplicationLogsService>>>,
}

/// What one durable flush saw before it ran.
#[derive(Debug, Clone, Copy)]
struct FlushObservation {
    /// Records already in the logs database when the flush started.
    stored_records: usize,
    /// Durable watermark when the flush started.
    watermark: Option<(u32, UInt256)>,
}

impl ObservedLogsStore {
    /// Wraps a backend that implements an explicit durable flush, so the flush
    /// this records is the one the backend actually runs.
    fn new(inner: Arc<dyn Store>, observations: Arc<Mutex<Vec<FlushObservation>>>) -> Self {
        Self {
            inner,
            armed: AtomicBool::new(false),
            delegates_flush: true,
            observations,
            service: Mutex::new(None),
        }
    }

    /// Wraps a backend that cannot fsync and stands in for one that can.
    ///
    /// A memory store has no durable-flush support to delegate to, so an
    /// unarmed flush reports success instead. That is what lets the
    /// memory-backed tests exercise the durability gate of a checkpoint
    /// without a real RocksDB directory.
    fn with_simulated_durability(
        inner: Arc<dyn Store>,
        observations: Arc<Mutex<Vec<FlushObservation>>>,
    ) -> Self {
        Self {
            delegates_flush: false,
            ..Self::new(inner, observations)
        }
    }

    /// Lets the wrapper read the durable watermark the service reports.
    fn watch(&self, service: &Arc<ApplicationLogsService>) {
        *self.service.lock().expect("service slot") = Some(Arc::downgrade(service));
    }

    /// Makes the next durable flush fail.
    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Number of records currently in the wrapped logs database.
    ///
    /// The records use byte keys, so this reads through a snapshot, which is
    /// also the path ApplicationLogs itself reads.
    fn stored_records(&self) -> usize {
        self.inner
            .snapshot()
            .find(None::<&Vec<u8>>, SeekDirection::Forward)
            .count()
    }
}

// Byte-keyed reads always go through a snapshot: `Store` only promises the
// `StorageKey` shaped read trait plus byte-keyed writes, and ApplicationLogs
// reads its records through `store.snapshot()`. Delegating `snapshot()` to the
// wrapped store therefore keeps that path intact without claiming a byte-keyed
// read trait the wrapped `dyn Store` cannot provide.
impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for ObservedLogsStore {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        ReadOnlyStoreGeneric::<StorageKey, StorageItem>::try_get(&*self.inner, key)
    }

    fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        ReadOnlyStoreGeneric::<StorageKey, StorageItem>::find(&*self.inner, key_prefix, direction)
    }
}

impl ReadOnlyStore for ObservedLogsStore {}

impl WriteStore<Vec<u8>, Vec<u8>> for ObservedLogsStore {
    fn delete(&mut self, _key: Vec<u8>) -> Result<(), StorageError> {
        // ApplicationLogs only ever writes through a snapshot, so a direct
        // store write means the write path changed under this wrapper.
        Err(StorageError::invalid_operation(
            "observed logs store does not forward direct deletes",
        ))
    }

    fn put(&mut self, _key: Vec<u8>, _value: Vec<u8>) -> Result<(), StorageError> {
        Err(StorageError::invalid_operation(
            "observed logs store does not forward direct puts",
        ))
    }
}

impl Store for ObservedLogsStore {
    fn snapshot(&self) -> Arc<dyn StoreSnapshot> {
        self.inner.snapshot()
    }

    fn on_new_snapshot(&self, handler: OnNewSnapshotDelegate) {
        self.inner.on_new_snapshot(handler);
    }

    fn try_flush_durable(&self) -> StorageResult<()> {
        // Count through a snapshot because the records use byte keys; the
        // snapshot sees exactly what the wrapped store would have written so far.
        let stored_records = self.stored_records();
        let watermark = self
            .service
            .lock()
            .expect("service slot")
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .and_then(|logs| logs.watermark());
        self.observations
            .lock()
            .expect("flush observations")
            .push(FlushObservation {
                stored_records,
                watermark,
            });
        if self.armed.load(Ordering::SeqCst) {
            return Err(StorageError::CommitFailed(
                "injected application logs durable flush failure".to_string(),
            ));
        }
        if self.delegates_flush {
            return self.inner.try_flush_durable();
        }
        Ok(())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A RocksDB-backed node with ApplicationLogs registered.
///
/// The importer only reports completion after a *fallible* durable flush,
/// which a memory store does not implement, so every end-to-end import test
/// needs a real backend. ApplicationLogs is registered before genesis is
/// persisted, exactly like the node bootstrap does, so the log stream of an
/// import covers every height it also covers in production.
///
/// One generated key is the whole committee of the node, so genesis names its
/// multisig as the consensus address and archives can carry genuinely signed
/// headers.
#[cfg(feature = "mdbx")]
struct TestNode {
    chain_path: String,
    system: Arc<NeoSystem>,
    /// The only committee member and validator of the node.
    validator: KeyPair,
    /// Multisig address of the validator, which every header must be signed for.
    consensus: UInt160,
    /// Network identifier every header signature is bound to.
    network: u32,
    chain_store: Arc<dyn Store>,
    logs_store: Arc<dyn Store>,
    logs: Arc<ApplicationLogsService>,
}

#[cfg(feature = "mdbx")]
impl TestNode {
    fn open(root: &Path) -> Self {
        Self::open_with_logs_store(
            root,
            KeyPair::generate().expect("validator keypair"),
            |store| store,
        )
    }

    /// Opens a node whose application-logs store is wrapped by `decorate`.
    ///
    /// The wrapper is how a test observes, or breaks, the logs durability gate
    /// of a checkpoint: the chain store stays a real MDBX store so its own
    /// fallible flush still succeeds. `validator` is the node's committee, so a
    /// reopened store keeps the validators its chain was built with.
    fn open_with_logs_store(
        root: &Path,
        validator: KeyPair,
        decorate: impl FnOnce(Arc<dyn Store>) -> Arc<dyn Store>,
    ) -> Self {
        Self::open_with_logs_store_and_retention(root, validator, None, decorate)
    }

    fn open_with_logs_store_and_retention(
        root: &Path,
        validator: KeyPair,
        logs_retention_blocks: Option<u32>,
        decorate: impl FnOnce(Arc<dyn Store>) -> Arc<dyn Store>,
    ) -> Self {
        let validator_key = validator
            .get_public_key_point()
            .expect("validator public key");
        let mut settings = neo_protocol::ProtocolSettings::testnet();
        settings.standby_committee = vec![validator_key.clone()];
        settings.validators_count = 1;
        let consensus = Contract::create_multi_sig_contract(1, &[validator_key]).script_hash();
        let chain_dir = root.join("chain");
        let logs_dir = root.join("application-logs");
        let chain_path = chain_dir.to_str().expect("ASCII chain path").to_string();
        let logs_path = logs_dir
            .to_str()
            .expect("ASCII application logs path")
            .to_string();

        let provider: Arc<dyn StoreProvider> = Arc::new(MdbxStoreProvider::new(
            MdbxConfig::from_storage_config(StorageConfig {
                path: chain_dir,
                read_only: false,
                ..Default::default()
            }),
        ));
        // The state service keeps its trie and root index in the same store
        // the importer writes, so the differential storage comparison below
        // covers the state roots as well.
        let state_settings = neo_system::state_service::StateServiceSettings {
            full_state: false,
            path: String::new(),
            network: settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: neo_primitives::UnhandledExceptionPolicy::Ignore,
        };
        let system = NeoSystem::new_with_state_service_deferring_genesis(
            settings.clone(),
            Some(provider),
            Some(chain_path.clone()),
            Some(state_settings),
        )
        .map_err(|err| anyhow::anyhow!(err.to_string()))
        .expect("mdbx-backed neo system");

        let raw_logs_store = system
            .store_provider()
            .get_store(&logs_path)
            .map_err(|err| anyhow::anyhow!(err.to_string()))
            .expect("application logs store");
        let logs_store = decorate(raw_logs_store);
        let logs = Arc::new(ApplicationLogsService::new(
            neo_rpc_server::application_logs::ApplicationLogsSettings {
                enabled: true,
                network: settings.network,
                path: logs_path,
                retention_blocks: logs_retention_blocks,
                ..Default::default()
            },
            Arc::clone(&logs_store),
        ));
        system
            .add_service::<ApplicationLogsService, _>(Arc::clone(&logs))
            .expect("register ApplicationLogs service");
        system
            .register_committing_handler(
                Arc::clone(&logs) as Arc<dyn CommittingHandler + Send + Sync>
            )
            .expect("register committing handler");
        system
            .register_committed_handler(
                Arc::clone(&logs) as Arc<dyn CommittedHandler + Send + Sync>
            )
            .expect("register committed handler");
        system
            .persist_genesis_if_absent()
            .map_err(|err| anyhow::anyhow!(err.to_string()))
            .expect("persist genesis");
        // Genesis records must be durable before the importer starts, exactly
        // as the node bootstrap leaves them. A wrapper that is armed to fail
        // only does so from the first checkpoint on, so this flush still runs.
        logs.try_flush_durable()
            .expect("genesis application logs flush");

        Self {
            chain_path,
            validator,
            consensus,
            network: settings.network,
            chain_store: system.store(),
            system,
            logs_store,
            logs,
        }
    }

    /// Hash of the tip an archive record must name as its predecessor.
    fn tip_hash(&self) -> UInt256 {
        read_local_checkpoint(&self.system)
            .expect("local checkpoint")
            .hash
    }

    fn import(
        &self,
        path: &Path,
        stop_height: Option<u32>,
        policy: ImportDrainPolicy,
    ) -> Result<ImportSummary> {
        import_acc_file_with_options(
            &self.system,
            path,
            Some(&self.chain_path),
            stop_height,
            Some(policy),
        )
    }

    fn chain_dump(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        dump_store(&self.chain_store)
    }

    fn logs_dump(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        dump_store(&self.logs_store)
    }

    async fn close(self) {
        let Self {
            system,
            chain_store,
            logs_store,
            logs,
            ..
        } = self;
        // The logs service owns a handle to the logs store, so it must go
        // before the store itself or a reopen keeps the backend locked.
        drop(logs);
        Arc::clone(&system).shutdown().await.expect("shutdown");
        // Every handle must be gone before a test reopens the same paths.
        drop(chain_store);
        drop(logs_store);
        drop(system);
    }
}

fn dump_store(store: &Arc<dyn Store>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let snapshot = store.snapshot();
    snapshot.find(None, SeekDirection::Forward).collect()
}

/// Builds an empty block on top of `prev_hash`.
fn empty_block(index: u32, prev_hash: UInt256) -> Block {
    let mut header = Header::new();
    header.set_index(index);
    header.set_prev_hash(prev_hash);
    header.set_next_consensus(UInt160::zero());
    header.set_timestamp(u64::from(index));
    header.witness = Witness::new();
    Block {
        header,
        transactions: Vec::new(),
    }
}

/// Signs the header of the empty block `index` on top of `prev_hash`.
///
/// `consensus` is the multisig address the predecessor names as its next
/// consensus, which is the address the header witness is checked against.
pub(in crate::sync) fn signed_empty_block(
    signer: &KeyPair,
    network: u32,
    consensus: UInt160,
    index: u32,
    prev_hash: UInt256,
) -> Block {
    let mut block = empty_block(index, prev_hash);
    block
        .header
        .set_timestamp(GENESIS_TIMESTAMP_MS + u64::from(index) * 15_000);
    block.header.set_next_consensus(consensus);
    // A witness is checked against the network identifier followed by the
    // header hash, which is what the `CheckMultisig` syscall signs.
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
    block
}

/// Signs a version-1 empty header.
///
/// `consensus` is the predecessor's `NextConsensus` (the address the witness is
/// checked against). `next_consensus` is the committee this header announces.
/// When `carry_script` is false the verification script is omitted, matching
/// steady-state HF_Iara headers.
fn signed_v1_empty_block(
    signer: &KeyPair,
    network: u32,
    _consensus: UInt160,
    next_consensus: UInt160,
    index: u32,
    prev_hash: UInt256,
    carry_script: bool,
) -> Block {
    let mut block = empty_block(index, prev_hash);
    block.header.set_version(1);
    block
        .header
        .set_timestamp(GENESIS_TIMESTAMP_MS + u64::from(index) * 15_000);
    block.header.set_next_consensus(next_consensus);
    let mut sign_data = Vec::with_capacity(36);
    sign_data.extend_from_slice(&network.to_le_bytes());
    sign_data.extend_from_slice(&block.header.hash().to_bytes());
    let signature = signer.sign(&sign_data).expect("sign header");
    let mut invocation = vec![OpCode::PUSHDATA1.byte(), signature.len() as u8];
    invocation.extend_from_slice(&signature);
    let verification = if carry_script {
        let signer_key = signer.get_public_key_point().expect("signer public key");
        Contract::create_multi_sig_redeem_script(1, std::slice::from_ref(&signer_key))
    } else {
        Vec::new()
    };
    block.header.witness = Witness::new_with_scripts(invocation, verification);
    block
}

/// Signs a block whose body is a serializable but unsigned transaction.
///
/// The header is a genuine validator signature and the merkle root matches the
/// body, so only transaction verification can reject the record. The
/// transaction has a signer and a non-empty script so it survives archive
/// decode; its empty witness is what `verify_block_transactions` rejects.
fn signed_block_with_unsigned_tx(
    signer: &KeyPair,
    network: u32,
    consensus: UInt160,
    index: u32,
    prev_hash: UInt256,
) -> Block {
    use neo_cryptography::MerkleTree;
    use neo_primitives::WitnessScope;
    use neo_protocol::payloads::{Signer, Transaction};

    let mut tx = Transaction::new();
    tx.set_nonce(index);
    tx.set_valid_until_block(index.saturating_add(100));
    tx.set_script(vec![OpCode::NOP.byte()]);
    tx.set_signers(vec![Signer::new(consensus, WitnessScope::NONE)]);
    tx.set_witnesses(vec![Witness::new()]);
    let mut block = empty_block(index, prev_hash);
    block
        .header
        .set_timestamp(GENESIS_TIMESTAMP_MS + u64::from(index) * 15_000);
    block.header.set_next_consensus(consensus);
    let root = MerkleTree::compute_root(&[tx.hash()]).expect("merkle root");
    block.header.set_merkle_root(root);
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
    block.transactions = vec![tx];
    block
}

/// Builds a linked run of `count` signed empty blocks on top of `first_prev`.
fn signed_empty_chain(
    signer: &KeyPair,
    network: u32,
    consensus: UInt160,
    count: u32,
    first_prev: UInt256,
) -> Vec<Block> {
    let mut blocks = Vec::with_capacity(count as usize);
    let mut prev_hash = first_prev;
    for item in 0..count {
        let mut block = signed_empty_block(signer, network, consensus, 1 + item, prev_hash);
        prev_hash = block.hash();
        blocks.push(block);
    }
    blocks
}

/// Writes an `.acc` archive holding exactly `blocks`.
fn write_archive(path: &Path, first_index: u32, blocks: &[Block]) {
    let mut acc = File::create(path).expect("create ACC");
    acc.write_all(&first_index.to_le_bytes())
        .expect("ACC start");
    acc.write_all(&(blocks.len() as u32).to_le_bytes())
        .expect("ACC count");
    for block in blocks {
        let mut writer = neo_primitives::codec::BinaryWriter::new();
        block.serialize(&mut writer).expect("serialize block");
        let payload = writer.into_bytes();
        acc.write_all(&(payload.len() as u32).to_le_bytes())
            .expect("block length");
        acc.write_all(&payload).expect("block payload");
    }
}

/// Writes a linked run of empty blocks on top of the node tip.
#[cfg(feature = "mdbx")]
fn write_empty_archive(path: &Path, node: &TestNode, count: u32) {
    let blocks = signed_empty_chain(
        &node.validator,
        node.network,
        node.consensus,
        count,
        node.tip_hash(),
    );
    write_archive(path, 1, &blocks);
}

fn test_policy(empty_batch_cap: usize, flush_interval: u64) -> ImportDrainPolicy {
    // Progress windows are pushed out of reach so a run is only split by the
    // boundary under test.
    ImportDrainPolicy::new(empty_batch_cap, flush_interval, 100_000, 60)
}

/// An ApplicationLogs service attached to a system for checkpoint tests.
struct AttachedLogs {
    logs: Arc<ApplicationLogsService>,
    store: Arc<ObservedLogsStore>,
}

/// Registers an ApplicationLogs service on `system` and returns it with the
/// memory store its commits land in.
///
/// The store is wrapped so its durable flush is fallible exactly as a RocksDB
/// logs store is, and so the flush itself can be observed or armed to fail.
fn attach_logs_service(system: &Arc<NeoSystem>) -> AttachedLogs {
    let store = Arc::new(ObservedLogsStore::with_simulated_durability(
        Arc::new(neo_storage::persistence::providers::MemoryStore::new()),
        Arc::new(Mutex::new(Vec::new())),
    ));
    let logs = Arc::new(ApplicationLogsService::new(
        neo_rpc_server::application_logs::ApplicationLogsSettings {
            enabled: true,
            network: system.settings().network,
            ..Default::default()
        },
        Arc::clone(&store) as Arc<dyn Store>,
    ));
    system
        .add_service::<ApplicationLogsService, _>(Arc::clone(&logs))
        .expect("register ApplicationLogs service");
    store.watch(&logs);
    AttachedLogs { logs, store }
}

/// Stages one block's records inside the open unit exactly the way the
/// committing and committed callbacks do, including the boundary the
/// watermark is taken from.
fn stage_block(logs: &ApplicationLogsService, system: &Arc<NeoSystem>, block: &Block) {
    let execution = block.clone();
    let snapshot = neo_storage::persistence::PersistenceDataCache::new(false);
    logs.blockchain_committing_handler(Some(system.as_ref()), &execution, &snapshot, &[]);
    logs.blockchain_committed_handler(Some(system.as_ref()), &execution);
}

mod part_1;
mod part_2;
mod progress;
