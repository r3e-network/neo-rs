//! Pure in-memory stateless block execution kernel (`zkNeo` / stateless witness foundation).
//!
//! Executes a Neo N3 [`Block`] against a cryptographically self-verifying
//! [`BlockExecutionWitness`] using the **exact canonical** `persist_block` pipeline
//! (`OnPersist` + `ApplicationEngine` + `PostPersist`) with zero disk I/O, zero
//! networking, zero Tokio runtime, and zero duplicated consensus logic.
//!
//! Self-contained, engine-agnostic stateless execution kernel living in `neo-execution`.
//! [`BlockExecutionWitness`] carries deduplicated content-addressed MPT node
//! bodies plus pre-block `LedgerContract` rows so an entire block (including
//! non-existence lookups, `Storage.Find` scans, and post-state root calculation)
//! executes deterministically offline.
//!
//! # Security model
//! - Every non-ledger (`contract_id != -4`) state read resolves through a
//!   hash-verified MPT rooted at [`BlockExecutionWitness::pre_state_root`].
//! - Every node blob supplied in [`BlockExecutionWitness::nodes`] is indexed solely
//!   by `Crypto::hash256(body)`; any tampered byte fails to match the expected
//!   child/root digest and fails closed with [`StatelessError::MissingWitnessNode`].
//! - Any missing witness node encountered during block execution sets a sticky
//!   error and aborts execution before returning a post-state root (no silent
//!   `None` fallback).
//! - Pre-block `LedgerContract` (`-4`) rows (excluded from Neo N3's MPT) are
//!   carried separately in [`BlockExecutionWitness::ledger_entries`].

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::ledger::persistence::{
    CommitParticipant, EngineFactory, EvidenceSink, ExecutionReceipt, FaultObservation,
    PersistOptions, RuntimeCacheSink, SnapshotStore, StoreTransactionPort, persist_block,
};
use neo_cryptography::Crypto;
use neo_cryptography::mpt_trie::{MptError, MptResult, MptStoreSnapshot, Node, Trie};
use neo_primitives::UInt256;
use neo_primitives::codec::MemoryReader;
use neo_primitives::codec::serializable::Serializable;
use neo_protocol::payloads::Block;
use neo_storage::persistence::{PersistenceDataCache, SeekDirection};
use neo_storage::types::{StorageItem, StorageKey};
use parking_lot::Mutex;

/// Dedicated storage id reserved for local StateRoot metadata (excluded from MPT).
pub const STATE_ROOT_STORAGE_ID: i32 = i32::MIN;

const LEDGER_CONTRACT_ID: i32 = -4;
const LEDGER_CONTRACT_ID_LE: [u8; 4] = LEDGER_CONTRACT_ID.to_le_bytes();
const STATE_ROOT_STORAGE_ID_LE: [u8; 4] = STATE_ROOT_STORAGE_ID.to_le_bytes();

const WITNESS_WIRE_MAGIC: &[u8; 4] = b"NBSW";
const WITNESS_WIRE_VERSION: u8 = 1;
const ZK_GUEST_INPUT_MAGIC: &[u8; 4] = b"NZKI";
const ZK_GUEST_INPUT_VERSION: u8 = 1;
const ZK_GUEST_INPUT_VERSION_V2: u8 = 2;
const ZK_BATCH_INPUT_MAGIC: &[u8; 4] = b"NZKB";
const ZK_BATCH_INPUT_VERSION: u8 = 1;

/// One transaction script execution bundled into an `NZKI` v2 zkVM frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZkTxExecutionRecord {
    /// Transaction hash bound into the zkVM public journal.
    pub tx_hash: UInt256,
    /// Transaction system fee cap in datoshi (`1e-8 GAS`).
    pub gas_limit_datoshi: u64,
    /// Raw NeoVM bytecode script executed inside the zkVM guest.
    pub script: Vec<u8>,
    /// Expected VM exit state (`1 = HALT`, `2 = FAULT`).
    pub expected_vm_state: u8,
    /// Expected exact consumed fee in femtoGAS (`1e-15 GAS`).
    pub expected_gas_femto: u128,
}

/// Packs 1..=64 contiguous `NZKI` v1/v2 block frames into an `NZKB` v1 chained batch frame.
pub fn encode_zk_batch_frame(block_frames: &[Vec<u8>]) -> Result<Vec<u8>, StatelessError> {
    if block_frames.is_empty() || block_frames.len() > 64 {
        return Err(StatelessError::CorruptWitnessNode(
            "NZKB batch block count must be 1..=64".to_string(),
        ));
    }
    let mut out = Vec::with_capacity(9 + block_frames.iter().map(|b| 4 + b.len()).sum::<usize>());
    out.extend_from_slice(ZK_BATCH_INPUT_MAGIC);
    out.push(ZK_BATCH_INPUT_VERSION);
    out.extend_from_slice(&(block_frames.len() as u32).to_le_bytes());
    for frame in block_frames {
        out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        out.extend_from_slice(frame);
    }
    Ok(out)
}
const MAX_WITNESS_NODES: usize = 65_536;
const MAX_WITNESS_NODE_BYTES: usize = 1024 * 1024;
const MAX_LEDGER_ENTRIES: usize = 16_384;
const MAX_LEDGER_KEY_BYTES: usize = 1024;
const MAX_LEDGER_VALUE_BYTES: usize = 16 * 1024 * 1024;

/// Errors returned by stateless witness verification or block execution.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StatelessError {
    /// A required MPT node hash was absent from [`BlockExecutionWitness::nodes`].
    #[error("missing witness MPT node {0}")]
    MissingWitnessNode(UInt256),
    /// A supplied witness node blob failed strict MPT deserialization.
    #[error("corrupt witness MPT node: {0}")]
    CorruptWitnessNode(String),
    /// A witness pre-state did not match the expected state root.
    #[error("pre-state root mismatch: expected {expected}, actual {actual}")]
    PreStateRootMismatch {
        /// Root hash declared by the witness or caller.
        expected: UInt256,
        /// Root hash computed from the supplied nodes/entries.
        actual: UInt256,
    },
    /// Underlying MPT traversal or update failure.
    #[error("witness MPT error: {0}")]
    InvalidTrie(String),
    /// Canonical `persist_block` execution failure.
    #[error("stateless block execution failed: {0}")]
    Execution(String),
}

/// Self-contained pre-state witness enabling diskless verification of one block.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlockExecutionWitness {
    /// MPT state root committed immediately before this block executes.
    pub pre_state_root: UInt256,
    /// Deduplicated canonical MPT node bodies (without trailing refcount bytes).
    pub nodes: Vec<Vec<u8>>,
    /// Pre-block `LedgerContract` (`-4`) rows (not included in Neo N3's MPT).
    pub ledger_entries: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Deterministic output produced by [`execute_block_stateless_with_engines`].
#[derive(Debug, Clone)]
pub struct StatelessBlockOutput {
    /// Verified state root prior to executing the block.
    pub pre_state_root: UInt256,
    /// Resulting MPT state root after applying the block's sorted changeset.
    pub post_state_root: UInt256,
    /// Sorted non-ledger storage changes `(raw_key, new_value_or_delete)`.
    pub changeset: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// Ordered execution receipts (`OnPersist`, transactions, `PostPersist`).
    pub receipts: Vec<ExecutionReceipt>,
}

impl BlockExecutionWitness {
    /// Encodes this witness into a compact, bounded deterministic wire frame
    /// (`magic(4) || version(1) || pre_state_root(32) || nodes || ledger_entries`).
    pub fn encode(&self) -> Result<Vec<u8>, StatelessError> {
        if self.nodes.len() > MAX_WITNESS_NODES {
            return Err(StatelessError::CorruptWitnessNode(format!(
                "witness node count {} exceeds limit {MAX_WITNESS_NODES}",
                self.nodes.len()
            )));
        }
        if self.ledger_entries.len() > MAX_LEDGER_ENTRIES {
            return Err(StatelessError::CorruptWitnessNode(format!(
                "ledger entry count {} exceeds limit {MAX_LEDGER_ENTRIES}",
                self.ledger_entries.len()
            )));
        }
        let mut out = Vec::with_capacity(
            4 + 1
                + 32
                + 4
                + self
                    .nodes
                    .iter()
                    .fold(0usize, |acc, n| acc.saturating_add(4 + n.len()))
                + 4
                + self.ledger_entries.iter().fold(0usize, |acc, (k, v)| {
                    acc.saturating_add(8 + k.len() + v.len())
                }),
        );
        out.extend_from_slice(WITNESS_WIRE_MAGIC);
        out.push(WITNESS_WIRE_VERSION);
        out.extend_from_slice(self.pre_state_root.as_ref());
        out.extend_from_slice(&(self.nodes.len() as u32).to_le_bytes());
        for node in &self.nodes {
            if node.len() > MAX_WITNESS_NODE_BYTES {
                return Err(StatelessError::CorruptWitnessNode(format!(
                    "witness node size {} exceeds limit {MAX_WITNESS_NODE_BYTES}",
                    node.len()
                )));
            }
            out.extend_from_slice(&(node.len() as u32).to_le_bytes());
            out.extend_from_slice(node);
        }
        out.extend_from_slice(&(self.ledger_entries.len() as u32).to_le_bytes());
        for (key, value) in &self.ledger_entries {
            if key.len() > MAX_LEDGER_KEY_BYTES || value.len() > MAX_LEDGER_VALUE_BYTES {
                return Err(StatelessError::CorruptWitnessNode(
                    "ledger witness entry exceeds size limit".to_string(),
                ));
            }
            out.extend_from_slice(&(key.len() as u32).to_le_bytes());
            out.extend_from_slice(key);
            out.extend_from_slice(&(value.len() as u32).to_le_bytes());
            out.extend_from_slice(value);
        }
        Ok(out)
    }

    /// Strictly decodes a [`BlockExecutionWitness`] wire frame, rejecting bad
    /// magic/version, oversized counts/blobs, truncation, or trailing bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, StatelessError> {
        let mut cursor = 0usize;
        let read_exact = |cur: &mut usize, len: usize| -> Result<&[u8], StatelessError> {
            let end = cur
                .checked_add(len)
                .ok_or_else(|| StatelessError::CorruptWitnessNode("length overflow".to_string()))?;
            if end > bytes.len() {
                return Err(StatelessError::CorruptWitnessNode(
                    "truncated witness wire payload".to_string(),
                ));
            }
            let slice = &bytes[*cur..end];
            *cur = end;
            Ok(slice)
        };
        let read_u32 = |cur: &mut usize| -> Result<u32, StatelessError> {
            let raw = read_exact(cur, 4)?;
            Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
        };

        if read_exact(&mut cursor, 4)? != WITNESS_WIRE_MAGIC {
            return Err(StatelessError::CorruptWitnessNode(
                "invalid witness wire magic".to_string(),
            ));
        }
        let version = read_exact(&mut cursor, 1)?[0];
        if version != WITNESS_WIRE_VERSION {
            return Err(StatelessError::CorruptWitnessNode(format!(
                "unsupported witness wire version {version}"
            )));
        }
        let pre_state_root = UInt256::from_bytes(read_exact(&mut cursor, 32)?)
            .map_err(|e| StatelessError::CorruptWitnessNode(e.to_string()))?;

        let node_count = read_u32(&mut cursor)? as usize;
        if node_count > MAX_WITNESS_NODES {
            return Err(StatelessError::CorruptWitnessNode(format!(
                "witness node count {node_count} exceeds limit {MAX_WITNESS_NODES}"
            )));
        }
        let mut nodes = Vec::with_capacity(node_count.min(256));
        for _ in 0..node_count {
            let len = read_u32(&mut cursor)? as usize;
            if len > MAX_WITNESS_NODE_BYTES {
                return Err(StatelessError::CorruptWitnessNode(format!(
                    "witness node size {len} exceeds limit {MAX_WITNESS_NODE_BYTES}"
                )));
            }
            nodes.push(read_exact(&mut cursor, len)?.to_vec());
        }

        let ledger_count = read_u32(&mut cursor)? as usize;
        if ledger_count > MAX_LEDGER_ENTRIES {
            return Err(StatelessError::CorruptWitnessNode(format!(
                "ledger entry count {ledger_count} exceeds limit {MAX_LEDGER_ENTRIES}"
            )));
        }
        let mut ledger_entries = Vec::with_capacity(ledger_count.min(64));
        for _ in 0..ledger_count {
            let key_len = read_u32(&mut cursor)? as usize;
            if key_len > MAX_LEDGER_KEY_BYTES {
                return Err(StatelessError::CorruptWitnessNode(
                    "ledger witness key exceeds limit".to_string(),
                ));
            }
            let key = read_exact(&mut cursor, key_len)?.to_vec();
            let val_len = read_u32(&mut cursor)? as usize;
            if val_len > MAX_LEDGER_VALUE_BYTES {
                return Err(StatelessError::CorruptWitnessNode(
                    "ledger witness value exceeds limit".to_string(),
                ));
            }
            let val = read_exact(&mut cursor, val_len)?.to_vec();
            ledger_entries.push((key, val));
        }

        if cursor != bytes.len() {
            return Err(StatelessError::CorruptWitnessNode(
                "unexpected trailing bytes in witness wire payload".to_string(),
            ));
        }

        Ok(Self {
            pre_state_root,
            nodes,
            ledger_entries,
        })
    }

    /// Encodes `(block_hash, self, mutations)` into the canonical `NZKI` guest
    /// frame consumed by `zkvm/neo-zk-guest` and `zkvm/sp1`.
    pub fn encode_zk_guest_input(
        &self,
        block_hash: UInt256,
        mutations: &[(Vec<u8>, Option<Vec<u8>>)],
    ) -> Result<Vec<u8>, StatelessError> {
        let witness_wire = self.encode()?;
        let mut out = Vec::with_capacity(
            4 + 1 + 32 + witness_wire.len() + 4 + mutations.len().saturating_mul(40),
        );
        out.extend_from_slice(ZK_GUEST_INPUT_MAGIC);
        out.push(ZK_GUEST_INPUT_VERSION);
        out.extend_from_slice(block_hash.as_ref());
        out.extend_from_slice(&witness_wire);
        out.extend_from_slice(&(mutations.len() as u32).to_le_bytes());
        for (key, value) in mutations {
            out.extend_from_slice(&(key.len() as u32).to_le_bytes());
            out.extend_from_slice(key);
            match value {
                Some(val) => {
                    out.push(1);
                    out.extend_from_slice(&(val.len() as u32).to_le_bytes());
                    out.extend_from_slice(val);
                }
                None => out.push(0),
            }
        }
        Ok(out)
    }

    /// Encodes `(block_hash, exec_fee_factor, self, tx_executions, mutations)`
    /// into the extended `NZKI` v2 guest frame verified by `zkvm/neo-zk-guest`
    /// and `zkvm/sp1` (in-circuit NeoVM + MPT verification).
    pub fn encode_zk_v2_guest_input(
        &self,
        block_hash: UInt256,
        exec_fee_factor: u32,
        tx_executions: &[ZkTxExecutionRecord],
        mutations: &[(Vec<u8>, Option<Vec<u8>>)],
    ) -> Result<Vec<u8>, StatelessError> {
        let witness_wire = self.encode()?;
        let mut out = Vec::with_capacity(
            4 + 1 + 32 + 4 + witness_wire.len() + 4 + tx_executions.len().saturating_mul(64) + 4,
        );
        out.extend_from_slice(ZK_GUEST_INPUT_MAGIC);
        out.push(ZK_GUEST_INPUT_VERSION_V2);
        out.extend_from_slice(block_hash.as_ref());
        out.extend_from_slice(&exec_fee_factor.to_le_bytes());
        out.extend_from_slice(&witness_wire);
        out.extend_from_slice(&(tx_executions.len() as u32).to_le_bytes());
        for tx in tx_executions {
            out.extend_from_slice(tx.tx_hash.as_ref());
            out.extend_from_slice(&tx.gas_limit_datoshi.to_le_bytes());
            out.extend_from_slice(&(tx.script.len() as u32).to_le_bytes());
            out.extend_from_slice(&tx.script);
            out.push(tx.expected_vm_state);
            out.extend_from_slice(&tx.expected_gas_femto.to_le_bytes());
        }
        out.extend_from_slice(&(mutations.len() as u32).to_le_bytes());
        for (key, value) in mutations {
            out.extend_from_slice(&(key.len() as u32).to_le_bytes());
            out.extend_from_slice(key);
            match value {
                Some(val) => {
                    out.push(1);
                    out.extend_from_slice(&(val.len() as u32).to_le_bytes());
                    out.extend_from_slice(val);
                }
                None => out.push(0),
            }
        }
        Ok(out)
    }

    /// Builds a self-contained witness from full pre-state storage entries
    /// (separating `LedgerContract` rows from MPT-anchored state) and verifies
    /// the resulting root matches `expected_pre_state_root`.
    pub fn from_pre_state_entries(
        entries: Vec<(Vec<u8>, Vec<u8>)>,
        expected_pre_state_root: UInt256,
    ) -> Result<Self, StatelessError> {
        let mut ledger_entries = Vec::new();
        let mut mpt_entries = Vec::new();
        for (k, v) in entries {
            if is_ledger_key(&k) {
                ledger_entries.push((k, v));
            } else if !is_state_root_key(&k) {
                mpt_entries.push((k, v));
            }
        }
        mpt_entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));

        let mem_nodes = Arc::new(MapMptStore::default());
        let mut trie = Trie::new(Arc::clone(&mem_nodes), None, true);
        for (k, v) in &mpt_entries {
            trie.put(k, v)
                .map_err(|e| StatelessError::InvalidTrie(e.to_string()))?;
        }
        trie.commit()
            .map_err(|e| StatelessError::InvalidTrie(e.to_string()))?;
        let computed = trie
            .root_hash()
            .unwrap_or_else(Trie::<MapMptStore>::empty_root_hash);
        if computed != expected_pre_state_root {
            return Err(StatelessError::PreStateRootMismatch {
                expected: expected_pre_state_root,
                actual: computed,
            });
        }
        let mut nodes = Vec::new();
        for raw in mem_nodes.values() {
            nodes.push(strip_refcount_byte(&raw)?);
        }
        Ok(Self {
            pre_state_root: expected_pre_state_root,
            nodes,
            ledger_entries,
        })
    }

    /// Trims `self.nodes` to the minimal subset of MPT nodes actually read when
    /// executing `block` and computing its `post_state_root`.
    pub fn trim_for_block_with_engines(
        &self,
        block: Block,
        engines: &dyn EngineFactory,
    ) -> Result<(Self, StatelessBlockOutput), StatelessError> {
        let touched = Arc::new(Mutex::new(BTreeMap::<UInt256, Vec<u8>>::new()));
        let output =
            execute_block_stateless_inner(block, self, engines, Some(Arc::clone(&touched)))?;
        let nodes = touched.lock().values().cloned().collect();
        Ok((
            Self {
                pre_state_root: self.pre_state_root,
                nodes,
                ledger_entries: self.ledger_entries.clone(),
            },
            output,
        ))
    }
}

/// Executes `block` strictly against the cryptographically verified `witness`
/// without disk I/O, networking, or a Tokio runtime.
pub fn execute_block_stateless_with_engines(
    block: Block,
    witness: &BlockExecutionWitness,
    engines: &dyn EngineFactory,
) -> Result<StatelessBlockOutput, StatelessError> {
    execute_block_stateless_inner(block, witness, engines, None)
}

#[inline]
fn is_ledger_key(key: &[u8]) -> bool {
    key.len() >= 4 && key[..4] == LEDGER_CONTRACT_ID_LE
}

#[inline]
fn is_state_root_key(key: &[u8]) -> bool {
    key.len() >= 4 && key[..4] == STATE_ROOT_STORAGE_ID_LE
}

fn strip_refcount_byte(raw: &[u8]) -> Result<Vec<u8>, StatelessError> {
    let mut reader = MemoryReader::new(raw);
    let node = Node::deserialize(&mut reader)
        .map_err(|e| StatelessError::CorruptWitnessNode(e.to_string()))?;
    if reader.position() != raw.len() {
        return Err(StatelessError::CorruptWitnessNode(format!(
            "unexpected trailing bytes after MPT node (pos={}, total={})",
            reader.position(),
            raw.len()
        )));
    }
    node.to_array_without_reference()
        .map_err(|e| StatelessError::CorruptWitnessNode(e.to_string()))
}

fn verify_witness_nodes(
    witness: &BlockExecutionWitness,
) -> Result<Arc<HashMap<UInt256, Vec<u8>>>, StatelessError> {
    let mut map = HashMap::with_capacity(witness.nodes.len());
    for raw in &witness.nodes {
        let mut with_ref = Vec::with_capacity(raw.len() + 1);
        with_ref.extend_from_slice(raw);
        with_ref.push(1u8);
        let mut reader = MemoryReader::new(&with_ref);
        let node = Node::deserialize(&mut reader)
            .map_err(|e| StatelessError::CorruptWitnessNode(e.to_string()))?;
        if reader.position() != with_ref.len() {
            return Err(StatelessError::CorruptWitnessNode(
                "witness node blob contains unexpected trailing bytes".to_string(),
            ));
        }
        let canonical = node
            .to_array_without_reference()
            .map_err(|e| StatelessError::CorruptWitnessNode(e.to_string()))?;
        if canonical != *raw {
            return Err(StatelessError::CorruptWitnessNode(
                "witness node blob is not canonically encoded without reference count".to_string(),
            ));
        }
        let hash = UInt256::from(Crypto::hash256(raw));
        map.insert(hash, raw.clone());
    }
    let empty_root = Trie::<MapMptStore>::empty_root_hash();
    if !witness.pre_state_root.is_zero()
        && witness.pre_state_root != empty_root
        && !map.contains_key(&witness.pre_state_root)
    {
        return Err(StatelessError::MissingWitnessNode(witness.pre_state_root));
    }
    Ok(Arc::new(map))
}

#[derive(Default)]
struct MapMptStore {
    nodes: Mutex<HashMap<Vec<u8>, Vec<u8>>>,
}

impl MapMptStore {
    fn values(&self) -> Vec<Vec<u8>> {
        self.nodes.lock().values().cloned().collect()
    }
}

impl MptStoreSnapshot for MapMptStore {
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        Ok(self.nodes.lock().get(key).cloned())
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
        self.nodes.lock().insert(key, value);
        Ok(())
    }

    fn delete(&self, key: Vec<u8>) -> MptResult<()> {
        self.nodes.lock().remove(&key);
        Ok(())
    }
}

struct VerifiedWitnessTrieStore {
    base: Arc<HashMap<UInt256, Vec<u8>>>,
    overlay: Mutex<HashMap<UInt256, Vec<u8>>>,
    sticky_error: Arc<Mutex<Option<StatelessError>>>,
    recorded: Option<Arc<Mutex<BTreeMap<UInt256, Vec<u8>>>>>,
}

impl VerifiedWitnessTrieStore {
    fn record_error(&self, err: StatelessError) {
        let mut slot = self.sticky_error.lock();
        if slot.is_none() {
            *slot = Some(err);
        }
    }

    fn lookup_hash(&self, hash: &UInt256) -> MptResult<Option<Vec<u8>>> {
        if let Some(val) = self.overlay.lock().get(hash) {
            return Ok(Some(val.clone()));
        }
        match self.base.get(hash) {
            Some(body) => {
                if let Some(ref rec) = self.recorded {
                    rec.lock().entry(*hash).or_insert_with(|| body.clone());
                }
                let mut with_ref = Vec::with_capacity(body.len() + 1);
                with_ref.extend_from_slice(body);
                with_ref.push(1u8);
                Ok(Some(with_ref))
            }
            None => {
                let err = StatelessError::MissingWitnessNode(*hash);
                let msg = err.to_string();
                self.record_error(err);
                Err(MptError::storage(msg))
            }
        }
    }
}

impl MptStoreSnapshot for VerifiedWitnessTrieStore {
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        if key.len() != 33 || key[0] != 0xf0 {
            return Ok(None);
        }
        let hash = UInt256::from_bytes(&key[1..])
            .map_err(|e| MptError::invalid(format!("invalid node hash key: {e}")))?;
        self.lookup_hash(&hash)
    }

    fn try_get_node(&self, _prefix: u8, hash: &UInt256) -> MptResult<Option<Vec<u8>>> {
        self.lookup_hash(hash)
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
        if key.len() == 33 && key[0] == 0xf0 {
            let hash = UInt256::from_bytes(&key[1..])
                .map_err(|e| MptError::invalid(format!("invalid node hash key: {e}")))?;
            self.overlay.lock().insert(hash, value);
        }
        Ok(())
    }

    fn put_with_hint_node(
        &self,
        _prefix: u8,
        hash: &UInt256,
        value: Vec<u8>,
        _known_absent_in_store: bool,
    ) -> MptResult<()> {
        self.overlay.lock().insert(*hash, value);
        Ok(())
    }

    fn put_full_state_node(&self, _prefix: u8, hash: &UInt256, value: Vec<u8>) -> MptResult<()> {
        self.overlay.lock().insert(*hash, value);
        Ok(())
    }

    fn delete(&self, key: Vec<u8>) -> MptResult<()> {
        if key.len() == 33
            && key[0] == 0xf0
            && let Ok(hash) = UInt256::from_bytes(&key[1..])
        {
            self.overlay.lock().remove(&hash);
        }
        Ok(())
    }

    fn delete_node(&self, _prefix: u8, hash: &UInt256) -> MptResult<()> {
        self.overlay.lock().remove(hash);
        Ok(())
    }
}

struct StatelessBackingView {
    pre_state_root: UInt256,
    trie_store: Arc<VerifiedWitnessTrieStore>,
    ledger: Arc<BTreeMap<Vec<u8>, Vec<u8>>>,
    sticky_error: Arc<Mutex<Option<StatelessError>>>,
}

impl StatelessBackingView {
    fn open_read_trie(&self) -> Trie<VerifiedWitnessTrieStore> {
        let empty = Trie::<VerifiedWitnessTrieStore>::empty_root_hash();
        let root_node = if self.pre_state_root.is_zero() || self.pre_state_root == empty {
            Node::new()
        } else {
            Node::new_hash(self.pre_state_root)
        };
        Trie::new_with_root_node(Arc::clone(&self.trie_store), root_node, false, None)
    }

    fn record_trie_err(&self, err: MptError) {
        let mut slot = self.sticky_error.lock();
        if slot.is_none() {
            *slot = Some(StatelessError::InvalidTrie(err.to_string()));
        }
    }

    fn get(&self, key: &StorageKey) -> Option<StorageItem> {
        let raw_key = key.to_array();
        if is_state_root_key(&raw_key) {
            return None;
        }
        if is_ledger_key(&raw_key) {
            return self
                .ledger
                .get(raw_key.as_slice())
                .map(|v| StorageItem::from_bytes(v.clone()));
        }
        let mut trie = self.open_read_trie();
        match trie.get(&raw_key) {
            Ok(Some(v)) => Some(StorageItem::from_bytes(v)),
            Ok(None) => None,
            Err(err) => {
                self.record_trie_err(err);
                None
            }
        }
    }

    fn find(
        &self,
        key_or_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Vec<(StorageKey, StorageItem)> {
        let prefix = key_or_prefix.map(StorageKey::to_array);
        let prefix_slice = prefix.as_deref().unwrap_or(&[]);
        let mut entries: Vec<(Vec<u8>, Vec<u8>)> = if prefix_slice.is_empty() {
            let mut all: Vec<(Vec<u8>, Vec<u8>)> = self
                .ledger
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let mut trie = self.open_read_trie();
            match trie.find(&[], None) {
                Ok(found) => {
                    for entry in found {
                        all.push((entry.key, entry.value));
                    }
                }
                Err(err) => self.record_trie_err(err),
            }
            all.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            all
        } else if is_state_root_key(prefix_slice) {
            Vec::new()
        } else if is_ledger_key(prefix_slice) {
            self.ledger
                .iter()
                .filter(|(k, _)| k.starts_with(prefix_slice))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        } else {
            let mut trie = self.open_read_trie();
            match trie.find(prefix_slice, None) {
                Ok(found) => found.into_iter().map(|e| (e.key, e.value)).collect(),
                Err(err) => {
                    self.record_trie_err(err);
                    Vec::new()
                }
            }
        };
        if matches!(direction, SeekDirection::Backward) {
            entries.reverse();
        }
        entries
            .into_iter()
            .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
            .collect()
    }
}

struct StatelessSnapshotStore {
    view: Arc<StatelessBackingView>,
    captured_changes: Arc<Mutex<Option<Vec<(Vec<u8>, Option<Vec<u8>>)>>>>,
}

struct StatelessTx {
    cache: Arc<PersistenceDataCache>,
    captured_changes: Arc<Mutex<Option<Vec<(Vec<u8>, Option<Vec<u8>>)>>>>,
}

impl StoreTransactionPort for StatelessTx {
    fn base_snapshot(&self) -> Arc<PersistenceDataCache> {
        Arc::clone(&self.cache)
    }

    fn commit(self: Box<Self>) -> Result<(), String> {
        let mut changes = self
            .cache
            .extract_raw_changes_excluding_contracts(&[LEDGER_CONTRACT_ID, STATE_ROOT_STORAGE_ID]);
        if changes.len() > 1 {
            changes.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        }
        *self.captured_changes.lock() = Some(changes);
        Ok(())
    }
}

impl SnapshotStore for StatelessSnapshotStore {
    fn open_transaction(
        &self,
        _options: &PersistOptions,
    ) -> Result<Box<dyn StoreTransactionPort>, crate::ledger::persistence::LedgerError> {
        let get_view = Arc::clone(&self.view);
        let find_view = Arc::clone(&self.view);
        let cache = PersistenceDataCache::new_with_store(
            false,
            Some(Arc::new(move |key| get_view.get(key))),
            Some(Arc::new(move |prefix, dir| find_view.find(prefix, dir))),
        );
        Ok(Box::new(StatelessTx {
            cache: Arc::new(cache),
            captured_changes: Arc::clone(&self.captured_changes),
        }))
    }
}

struct NoopRuntimeCache;

impl RuntimeCacheSink for NoopRuntimeCache {
    fn record_block(&self, _block: &Block) -> Result<(), String> {
        Ok(())
    }

    fn record_tip(&self, _index: u32) {}

    fn broadcast_block_received(&self, _block_hash: String, _block_height: u32) {}
}

struct NoopEvidenceSink;

impl EvidenceSink for NoopEvidenceSink {
    fn available_capacity(&self) -> usize {
        0
    }

    fn try_emit(&self, _observation: &FaultObservation) -> bool {
        false
    }

    fn record_dropped(&self, _count: u64) {}
}

fn execute_block_stateless_inner(
    block: Block,
    witness: &BlockExecutionWitness,
    engines: &dyn EngineFactory,
    recorded: Option<Arc<Mutex<BTreeMap<UInt256, Vec<u8>>>>>,
) -> Result<StatelessBlockOutput, StatelessError> {
    let verified_nodes = verify_witness_nodes(witness)?;
    let sticky_error = Arc::new(Mutex::new(None));
    let trie_store = Arc::new(VerifiedWitnessTrieStore {
        base: verified_nodes,
        overlay: Mutex::new(HashMap::new()),
        sticky_error: Arc::clone(&sticky_error),
        recorded,
    });
    let ledger: Arc<BTreeMap<Vec<u8>, Vec<u8>>> =
        Arc::new(witness.ledger_entries.iter().cloned().collect());
    let view = Arc::new(StatelessBackingView {
        pre_state_root: witness.pre_state_root,
        trie_store: Arc::clone(&trie_store),
        ledger,
        sticky_error: Arc::clone(&sticky_error),
    });
    let captured_changes = Arc::new(Mutex::new(None));
    let snapshot_store = StatelessSnapshotStore {
        view,
        captured_changes: Arc::clone(&captured_changes),
    };
    let participants: &[Arc<dyn CommitParticipant>] = &[];
    let persist_receipt = persist_block(
        block,
        &snapshot_store,
        engines,
        &NoopRuntimeCache,
        &NoopEvidenceSink,
        participants,
        &PersistOptions::offline_import(),
    )
    .map_err(|err| {
        if let Some(witness_err) = sticky_error.lock().take() {
            return witness_err;
        }
        StatelessError::Execution(err.to_string())
    })?;
    if let Some(witness_err) = sticky_error.lock().take() {
        return Err(witness_err);
    }

    let changeset = captured_changes.lock().take().unwrap_or_default();
    let post_state_root = if changeset.is_empty() {
        witness.pre_state_root
    } else {
        let empty = Trie::<VerifiedWitnessTrieStore>::empty_root_hash();
        let root_node = if witness.pre_state_root.is_zero() || witness.pre_state_root == empty {
            Node::new()
        } else {
            Node::new_hash(witness.pre_state_root)
        };
        let mut trie = Trie::new_with_root_node(Arc::clone(&trie_store), root_node, true, None);
        trie.apply_sorted_batch(&changeset, false).map_err(|e| {
            if let Some(witness_err) = sticky_error.lock().take() {
                return witness_err;
            }
            StatelessError::InvalidTrie(e.to_string())
        })?;
        trie.commit().map_err(|e| {
            if let Some(witness_err) = sticky_error.lock().take() {
                return witness_err;
            }
            StatelessError::InvalidTrie(e.to_string())
        })?;
        if let Some(witness_err) = sticky_error.lock().take() {
            return Err(witness_err);
        }
        trie.root_hash().unwrap_or(empty)
    };

    Ok(StatelessBlockOutput {
        pre_state_root: witness.pre_state_root,
        post_state_root,
        changeset,
        receipts: persist_receipt.receipts,
    })
}
