//! Pure `#![no_std]` + `alloc` zkNeo guest verification library.
//!
//! Verifies a canonical Neo N3 `NBSW` `BlockExecutionWitness` (matching
//! `neo-execution::stateless`), applies deterministic `(key, Option<value>)`
//! state transitions directly against the hash-verified MPT, and commits a
//! compact 112-byte [`ZkPublicJournal`] suitable for SP1 / RISC Zero / RV32IM
//! zkVM circuits.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

pub mod mpt;
pub mod vm;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use mpt::{
    MptNode, MptVerifyError, WitnessNodeStore, delete_node, empty_root_hash, hash256, put_node,
    to_nibbles,
};
use neo_primitives::UInt256;
use vm::{VmVerifyError, execute_script, hash_tx_execution_entry};

const WITNESS_WIRE_MAGIC: &[u8; 4] = b"NBSW";
const WITNESS_WIRE_VERSION: u8 = 1;
const GUEST_INPUT_MAGIC: &[u8; 4] = b"NZKI";
const GUEST_INPUT_VERSION_V1: u8 = 1;
const GUEST_INPUT_VERSION_V2: u8 = 2;
const BATCH_INPUT_MAGIC: &[u8; 4] = b"NZKB";
const BATCH_INPUT_VERSION: u8 = 1;
const JOURNAL_MAGIC: &[u8; 4] = b"NZKJ";
const JOURNAL_VERSION_V1: u8 = 1;
const JOURNAL_VERSION_V2: u8 = 2;

const MAX_WITNESS_NODES: usize = 65_536;
const MAX_WITNESS_NODE_BYTES: usize = 1024 * 1024;
const MAX_LEDGER_ENTRIES: usize = 16_384;
const MAX_LEDGER_KEY_BYTES: usize = 1024;
const MAX_LEDGER_VALUE_BYTES: usize = 16 * 1024 * 1024;
const MAX_MUTATIONS: usize = 65_536;
const MAX_TX_EXECUTIONS: usize = 5_000;
const MAX_BATCH_BLOCKS: usize = 64;
const MAX_BATCH_BLOCK_BYTES: usize = 8 * 1024 * 1024;

/// Public journal v1 byte size (`magic(4)+ver(1)+pad(3)+pre(32)+post(32)+block_hash(32)+muts(4)+nodes(4)`).
pub const JOURNAL_ENCODED_LEN: usize = 112;
/// Public journal v2 byte size (binds `tx_exec_root`, `block_count`, `tx_count`, `total_gas_femto`).
pub const JOURNAL_V2_ENCODED_LEN: usize = 160;

/// Journal mode tag for single-block v2 proofs (with verified NeoVM scripts).
pub const JOURNAL_MODE_BLOCK_V2: u8 = 2;
/// Journal mode tag for chained multi-block `NZKB` batch proofs.
pub const JOURNAL_MODE_BATCH: u8 = 3;

/// Errors returned by the `zkNeo` guest verifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZkError {
    /// Wire format header, length, truncation, or trailing bytes invalid.
    CorruptInput(String),
    /// Referenced MPT node digest missing from the content-addressed witness.
    MissingWitnessNode(UInt256),
    /// Invalid MPT node or depth/key bound breach.
    InvalidTrie(String),
    /// Unsupported NeoVM opcode or script limit exceeded inside guest.
    VmUnsupported(String),
    /// Executed NeoVM state or exact femtoGAS diverged from claimed values.
    VmMismatch(String),
    /// Chained multi-block batch had a pre/post state root discontinuity.
    ChainRootMismatch {
        /// Zero-based index of the discontinuous block in the batch.
        block_index: u32,
        /// Previous block's computed post-state root.
        expected: UInt256,
        /// Current block's declared pre-state root.
        actual: UInt256,
    },
}

/// Decoded canonical Neo N3 `NBSW` witness frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WitnessFrame {
    /// MPT state root prior to block execution.
    pub pre_state_root: UInt256,
    /// Deduplicated canonical MPT node bodies (without trailing refcount).
    pub nodes: Vec<Vec<u8>>,
    /// Pre-block `LedgerContract` (`-4`) entries excluded from Neo N3's MPT.
    pub ledger_entries: Vec<(Vec<u8>, Vec<u8>)>,
}

/// One deterministic storage mutation `(raw_key, Some(value) | None)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateMutation {
    /// Full storage key (`contract_id_le || suffix`).
    pub key: Vec<u8>,
    /// New value (`Some`) or deletion (`None`).
    pub value: Option<Vec<u8>>,
}

/// One transaction script execution verified in-circuit inside `NZKI` v2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZkTxExecution {
    /// Transaction hash bound into `tx_exec_root`.
    pub tx_hash: UInt256,
    /// Transaction execution fee cap in datoshi (`1e-8 GAS`).
    pub gas_limit_datoshi: u64,
    /// Raw NeoVM bytecode script.
    pub script: Vec<u8>,
    /// Claimed VM exit state ([`vm::VM_STATE_HALT`] or [`vm::VM_STATE_FAULT`]).
    pub expected_vm_state: u8,
    /// Claimed exact execution fee consumed in femtoGAS (`1e-15 GAS`).
    pub expected_gas_femto: u128,
}

/// Complete zkVM guest input frame (`NZKI` v1 or v2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZkGuestInput {
    /// Block hash committed into the public journal.
    pub block_hash: UInt256,
    /// Pre-`HF_Huyao` execution fee factor (`30` on Neo N3 MainNet).
    pub exec_fee_factor: u32,
    /// Canonical `NBSW` pre-state witness frame.
    pub witness: WitnessFrame,
    /// Optional transaction script executions verified inside the zkVM (`NZKI` v2).
    pub tx_executions: Vec<ZkTxExecution>,
    /// Ordered non-ledger storage mutations to apply to the verified MPT.
    pub mutations: Vec<StateMutation>,
}

/// Publicly committed proof output (`NZKJ` v1, fixed 112 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZkPublicJournal {
    /// Verified pre-block MPT state root.
    pub pre_state_root: UInt256,
    /// Computed post-block MPT state root.
    pub post_state_root: UInt256,
    /// Block hash bound into this proof.
    pub block_hash: UInt256,
    /// Number of state mutations applied.
    pub mutation_count: u32,
    /// Number of content-addressed witness nodes resolved during proof execution.
    pub resolved_nodes_count: u32,
}

/// Publicly committed proof output (`NZKJ` v2, fixed 160 bytes) for
/// script-verified single blocks (`NZKI` v2) and chained multi-block batches (`NZKB` v1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZkPublicJournalV2 {
    /// [`JOURNAL_MODE_BLOCK_V2`] or [`JOURNAL_MODE_BATCH`].
    pub mode: u8,
    /// Pre-state root of the first block in the proof.
    pub pre_state_root: UInt256,
    /// Post-state root of the final block in the proof.
    pub post_state_root: UInt256,
    /// Hash of the final block in the proof.
    pub last_block_hash: UInt256,
    /// Chained `Hash256` commitment over all in-circuit NeoVM tx executions.
    pub tx_exec_root: UInt256,
    /// Number of contiguous blocks verified.
    pub block_count: u32,
    /// Total number of transaction scripts verified in-circuit.
    pub tx_count: u32,
    /// Sum of verified femtoGAS consumed across all executed scripts (saturated to `u64`).
    pub total_gas_femto: u64,
    /// Total state mutations applied across all blocks.
    pub mutation_count: u32,
    /// Total content-addressed witness nodes resolved across all blocks.
    pub resolved_nodes_count: u32,
}

impl ZkPublicJournalV2 {
    /// Encodes this v2 journal into a fixed 160-byte canonical buffer.
    #[must_use]
    pub fn encode(&self) -> [u8; JOURNAL_V2_ENCODED_LEN] {
        let mut out = [0u8; JOURNAL_V2_ENCODED_LEN];
        out[0..4].copy_from_slice(JOURNAL_MAGIC);
        out[4] = JOURNAL_VERSION_V2;
        out[5] = self.mode;
        out[8..40].copy_from_slice(self.pre_state_root.as_ref());
        out[40..72].copy_from_slice(self.post_state_root.as_ref());
        out[72..104].copy_from_slice(self.last_block_hash.as_ref());
        out[104..136].copy_from_slice(self.tx_exec_root.as_ref());
        out[136..140].copy_from_slice(&self.block_count.to_le_bytes());
        out[140..144].copy_from_slice(&self.tx_count.to_le_bytes());
        out[144..152].copy_from_slice(&self.total_gas_femto.to_le_bytes());
        out[152..156].copy_from_slice(&self.mutation_count.to_le_bytes());
        out[156..160].copy_from_slice(&self.resolved_nodes_count.to_le_bytes());
        out
    }

    /// Strictly decodes a 160-byte canonical `NZKJ` v2 journal.
    pub fn decode(bytes: &[u8]) -> Result<Self, ZkError> {
        if bytes.len() != JOURNAL_V2_ENCODED_LEN {
            return Err(ZkError::CorruptInput("invalid v2 journal length".to_string()));
        }
        if &bytes[0..4] != JOURNAL_MAGIC || bytes[4] != JOURNAL_VERSION_V2 {
            return Err(ZkError::CorruptInput(
                "invalid v2 journal magic or version".to_string(),
            ));
        }
        if bytes[6..8] != [0, 0] {
            return Err(ZkError::CorruptInput(
                "non-zero v2 journal reserved bytes".to_string(),
            ));
        }
        let read_h = |off: usize| -> UInt256 {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&bytes[off..off + 32]);
            UInt256::from(arr)
        };
        Ok(Self {
            mode: bytes[5],
            pre_state_root: read_h(8),
            post_state_root: read_h(40),
            last_block_hash: read_h(72),
            tx_exec_root: read_h(104),
            block_count: u32::from_le_bytes([bytes[136], bytes[137], bytes[138], bytes[139]]),
            tx_count: u32::from_le_bytes([bytes[140], bytes[141], bytes[142], bytes[143]]),
            total_gas_femto: u64::from_le_bytes([
                bytes[144], bytes[145], bytes[146], bytes[147], bytes[148], bytes[149], bytes[150],
                bytes[151],
            ]),
            mutation_count: u32::from_le_bytes([bytes[152], bytes[153], bytes[154], bytes[155]]),
            resolved_nodes_count: u32::from_le_bytes([
                bytes[156], bytes[157], bytes[158], bytes[159],
            ]),
        })
    }
}

/// Decoded public journal (either `NZKJ` v1 112-byte or `NZKJ` v2 160-byte).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnyZkPublicJournal {
    /// Legacy v1 MPT-only journal (112 bytes).
    V1(ZkPublicJournal),
    /// Extended v2 script-verified or multi-block batch journal (160 bytes).
    V2(ZkPublicJournalV2),
}

impl AnyZkPublicJournal {
    /// Strictly decodes either a 112-byte v1 or 160-byte v2 `NZKJ` journal.
    pub fn decode(bytes: &[u8]) -> Result<Self, ZkError> {
        if bytes.len() == JOURNAL_ENCODED_LEN {
            return Ok(Self::V1(ZkPublicJournal::decode(bytes)?));
        }
        if bytes.len() == JOURNAL_V2_ENCODED_LEN {
            return Ok(Self::V2(ZkPublicJournalV2::decode(bytes)?));
        }
        Err(ZkError::CorruptInput("unrecognized NZKJ journal length".to_string()))
    }
}

impl ZkPublicJournal {
    /// Encodes this journal to the canonical 112-byte public output buffer.
    #[must_use]
    pub fn encode(&self) -> [u8; JOURNAL_ENCODED_LEN] {
        let mut out = [0u8; JOURNAL_ENCODED_LEN];
        out[0..4].copy_from_slice(JOURNAL_MAGIC);
        out[4] = JOURNAL_VERSION_V1;
        out[8..40].copy_from_slice(self.pre_state_root.as_ref());
        out[40..72].copy_from_slice(self.post_state_root.as_ref());
        out[72..104].copy_from_slice(self.block_hash.as_ref());
        out[104..108].copy_from_slice(&self.mutation_count.to_le_bytes());
        out[108..112].copy_from_slice(&self.resolved_nodes_count.to_le_bytes());
        out
    }

    /// Strictly decodes a 112-byte canonical public journal buffer.
    pub fn decode(bytes: &[u8]) -> Result<Self, ZkError> {
        if bytes.len() != JOURNAL_ENCODED_LEN {
            return Err(ZkError::CorruptInput("invalid journal length".to_string()));
        }
        if &bytes[0..4] != JOURNAL_MAGIC || bytes[4] != JOURNAL_VERSION_V1 {
            return Err(ZkError::CorruptInput(
                "invalid journal magic or version".to_string(),
            ));
        }
        if bytes[5..8] != [0, 0, 0] {
            return Err(ZkError::CorruptInput(
                "non-zero journal reserved bytes".to_string(),
            ));
        }
        let mut pre = [0u8; 32];
        pre.copy_from_slice(&bytes[8..40]);
        let mut post = [0u8; 32];
        post.copy_from_slice(&bytes[40..72]);
        let mut bh = [0u8; 32];
        bh.copy_from_slice(&bytes[72..104]);
        Ok(Self {
            pre_state_root: UInt256::from(pre),
            post_state_root: UInt256::from(post),
            block_hash: UInt256::from(bh),
            mutation_count: u32::from_le_bytes([bytes[104], bytes[105], bytes[106], bytes[107]]),
            resolved_nodes_count: u32::from_le_bytes([
                bytes[108], bytes[109], bytes[110], bytes[111],
            ]),
        })
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn read_exact(&mut self, len: usize) -> Result<&'a [u8], ZkError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| ZkError::CorruptInput("length overflow".to_string()))?;
        if end > self.bytes.len() {
            return Err(ZkError::CorruptInput("truncated input".to_string()));
        }
        let out = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn read_u32(&mut self) -> Result<u32, ZkError> {
        let raw = self.read_exact(4)?;
        Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, ZkError> {
        let raw = self.read_exact(8)?;
        Ok(u64::from_le_bytes([
            raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
        ]))
    }

    fn read_u128(&mut self) -> Result<u128, ZkError> {
        let raw = self.read_exact(16)?;
        Ok(u128::from_le_bytes([
            raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7], raw[8], raw[9], raw[10],
            raw[11], raw[12], raw[13], raw[14], raw[15],
        ]))
    }

    fn read_hash(&mut self) -> Result<UInt256, ZkError> {
        let raw = self.read_exact(32)?;
        let mut arr = [0u8; 32];
        arr.copy_from_slice(raw);
        Ok(UInt256::from(arr))
    }
}

/// Strictly decodes a canonical Neo N3 `NBSW` `BlockExecutionWitness` frame.
pub fn decode_witness_frame(bytes: &[u8]) -> Result<WitnessFrame, ZkError> {
    let mut c = Cursor::new(bytes);
    let frame = decode_witness_from(&mut c)?;
    if c.pos != bytes.len() {
        return Err(ZkError::CorruptInput(
            "trailing bytes after NBSW witness".to_string(),
        ));
    }
    Ok(frame)
}

fn decode_witness_from(c: &mut Cursor<'_>) -> Result<WitnessFrame, ZkError> {
    if c.read_exact(4)? != WITNESS_WIRE_MAGIC {
        return Err(ZkError::CorruptInput("invalid NBSW magic".to_string()));
    }
    let version = c.read_exact(1)?[0];
    if version != WITNESS_WIRE_VERSION {
        return Err(ZkError::CorruptInput("unsupported NBSW version".to_string()));
    }
    let pre_state_root = c.read_hash()?;
    let node_count = c.read_u32()? as usize;
    if node_count > MAX_WITNESS_NODES {
        return Err(ZkError::CorruptInput(
            "witness node count exceeded".to_string(),
        ));
    }
    let mut nodes = Vec::with_capacity(node_count.min(256));
    for _ in 0..node_count {
        let len = c.read_u32()? as usize;
        if len > MAX_WITNESS_NODE_BYTES {
            return Err(ZkError::CorruptInput(
                "witness node size exceeded".to_string(),
            ));
        }
        nodes.push(c.read_exact(len)?.to_vec());
    }
    let ledger_count = c.read_u32()? as usize;
    if ledger_count > MAX_LEDGER_ENTRIES {
        return Err(ZkError::CorruptInput(
            "ledger entry count exceeded".to_string(),
        ));
    }
    let mut ledger_entries = Vec::with_capacity(ledger_count.min(64));
    for _ in 0..ledger_count {
        let klen = c.read_u32()? as usize;
        if klen > MAX_LEDGER_KEY_BYTES {
            return Err(ZkError::CorruptInput(
                "ledger key size exceeded".to_string(),
            ));
        }
        let k = c.read_exact(klen)?.to_vec();
        let vlen = c.read_u32()? as usize;
        if vlen > MAX_LEDGER_VALUE_BYTES {
            return Err(ZkError::CorruptInput(
                "ledger value size exceeded".to_string(),
            ));
        }
        let v = c.read_exact(vlen)?.to_vec();
        ledger_entries.push((k, v));
    }
    Ok(WitnessFrame {
        pre_state_root,
        nodes,
        ledger_entries,
    })
}

fn encode_witness_into(witness: &WitnessFrame, out: &mut Vec<u8>) {
    out.extend_from_slice(WITNESS_WIRE_MAGIC);
    out.push(WITNESS_WIRE_VERSION);
    out.extend_from_slice(witness.pre_state_root.as_ref());
    out.extend_from_slice(&(witness.nodes.len() as u32).to_le_bytes());
    for node in &witness.nodes {
        out.extend_from_slice(&(node.len() as u32).to_le_bytes());
        out.extend_from_slice(node);
    }
    out.extend_from_slice(&(witness.ledger_entries.len() as u32).to_le_bytes());
    for (k, v) in &witness.ledger_entries {
        out.extend_from_slice(&(k.len() as u32).to_le_bytes());
        out.extend_from_slice(k);
        out.extend_from_slice(&(v.len() as u32).to_le_bytes());
        out.extend_from_slice(v);
    }
}

fn encode_mutations_into(mutations: &[StateMutation], out: &mut Vec<u8>) {
    out.extend_from_slice(&(mutations.len() as u32).to_le_bytes());
    for m in mutations {
        out.extend_from_slice(&(m.key.len() as u32).to_le_bytes());
        out.extend_from_slice(&m.key);
        match &m.value {
            Some(val) => {
                out.push(1);
                out.extend_from_slice(&(val.len() as u32).to_le_bytes());
                out.extend_from_slice(val);
            }
            None => out.push(0),
        }
    }
}

/// Encodes a [`ZkGuestInput`] into the legacy `NZKI` v1 guest frame (MPT only).
pub fn encode_guest_input(input: &ZkGuestInput) -> Result<Vec<u8>, ZkError> {
    if input.witness.nodes.len() > MAX_WITNESS_NODES
        || input.witness.ledger_entries.len() > MAX_LEDGER_ENTRIES
        || input.mutations.len() > MAX_MUTATIONS
    {
        return Err(ZkError::CorruptInput("input count limit exceeded".to_string()));
    }
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(GUEST_INPUT_MAGIC);
    out.push(GUEST_INPUT_VERSION_V1);
    out.extend_from_slice(input.block_hash.as_ref());
    encode_witness_into(&input.witness, &mut out);
    encode_mutations_into(&input.mutations, &mut out);
    Ok(out)
}

/// Encodes a [`ZkGuestInput`] into the extended `NZKI` v2 guest frame (binding
/// `exec_fee_factor`, in-circuit NeoVM script executions, and MPT mutations).
pub fn encode_guest_input_v2(input: &ZkGuestInput) -> Result<Vec<u8>, ZkError> {
    if input.witness.nodes.len() > MAX_WITNESS_NODES
        || input.witness.ledger_entries.len() > MAX_LEDGER_ENTRIES
        || input.mutations.len() > MAX_MUTATIONS
        || input.tx_executions.len() > MAX_TX_EXECUTIONS
    {
        return Err(ZkError::CorruptInput("v2 input count limit exceeded".to_string()));
    }
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(GUEST_INPUT_MAGIC);
    out.push(GUEST_INPUT_VERSION_V2);
    out.extend_from_slice(input.block_hash.as_ref());
    out.extend_from_slice(&input.exec_fee_factor.to_le_bytes());
    encode_witness_into(&input.witness, &mut out);
    out.extend_from_slice(&(input.tx_executions.len() as u32).to_le_bytes());
    for tx in &input.tx_executions {
        if tx.script.len() > vm::MAX_SCRIPT_SIZE {
            return Err(ZkError::CorruptInput("tx script exceeds MAX_SCRIPT_SIZE".to_string()));
        }
        out.extend_from_slice(tx.tx_hash.as_ref());
        out.extend_from_slice(&tx.gas_limit_datoshi.to_le_bytes());
        out.extend_from_slice(&(tx.script.len() as u32).to_le_bytes());
        out.extend_from_slice(&tx.script);
        out.push(tx.expected_vm_state);
        out.extend_from_slice(&tx.expected_gas_femto.to_le_bytes());
    }
    encode_mutations_into(&input.mutations, &mut out);
    Ok(out)
}

/// Encodes a contiguous slice of `NZKI` v1/v2 block frames into an `NZKB` v1
/// multi-block chained proof frame.
pub fn encode_batch_input(block_frames: &[Vec<u8>]) -> Result<Vec<u8>, ZkError> {
    if block_frames.is_empty() || block_frames.len() > MAX_BATCH_BLOCKS {
        return Err(ZkError::CorruptInput(
            "NZKB batch block count must be 1..=64".to_string(),
        ));
    }
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(BATCH_INPUT_MAGIC);
    out.push(BATCH_INPUT_VERSION);
    out.extend_from_slice(&(block_frames.len() as u32).to_le_bytes());
    for frame in block_frames {
        if frame.len() > MAX_BATCH_BLOCK_BYTES {
            return Err(ZkError::CorruptInput("NZKB block frame exceeds limit".to_string()));
        }
        out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        out.extend_from_slice(frame);
    }
    Ok(out)
}

fn decode_mutations_from(c: &mut Cursor<'_>) -> Result<Vec<StateMutation>, ZkError> {
    let mut_count = c.read_u32()? as usize;
    if mut_count > MAX_MUTATIONS {
        return Err(ZkError::CorruptInput("mutation count exceeded".to_string()));
    }
    let mut mutations = Vec::with_capacity(mut_count.min(256));
    for _ in 0..mut_count {
        let klen = c.read_u32()? as usize;
        if klen > 68 {
            return Err(ZkError::CorruptInput("mutation key exceeds 68 bytes".to_string()));
        }
        let key = c.read_exact(klen)?.to_vec();
        let tag = c.read_exact(1)?[0];
        let value = match tag {
            0 => None,
            1 => {
                let vlen = c.read_u32()? as usize;
                if vlen > mpt::MAX_VALUE_LENGTH {
                    return Err(ZkError::CorruptInput("mutation value exceeds limit".to_string()));
                }
                Some(c.read_exact(vlen)?.to_vec())
            }
            _ => return Err(ZkError::CorruptInput("invalid mutation tag".to_string())),
        };
        mutations.push(StateMutation { key, value });
    }
    Ok(mutations)
}

/// Strictly decodes an `NZKI` v1 or v2 guest input frame.
pub fn decode_guest_input(bytes: &[u8]) -> Result<ZkGuestInput, ZkError> {
    let mut c = Cursor::new(bytes);
    if c.read_exact(4)? != GUEST_INPUT_MAGIC {
        return Err(ZkError::CorruptInput("invalid NZKI magic".to_string()));
    }
    let version = c.read_exact(1)?[0];
    let block_hash = c.read_hash()?;
    let (exec_fee_factor, witness, tx_executions) = match version {
        GUEST_INPUT_VERSION_V1 => {
            let witness = decode_witness_from(&mut c)?;
            (30u32, witness, Vec::new())
        }
        GUEST_INPUT_VERSION_V2 => {
            let exec_fee_factor = c.read_u32()?;
            let witness = decode_witness_from(&mut c)?;
            let tx_count = c.read_u32()? as usize;
            if tx_count > MAX_TX_EXECUTIONS {
                return Err(ZkError::CorruptInput("tx execution count exceeded".to_string()));
            }
            let mut txs = Vec::with_capacity(tx_count.min(64));
            for _ in 0..tx_count {
                let tx_hash = c.read_hash()?;
                let gas_limit_datoshi = c.read_u64()?;
                let script_len = c.read_u32()? as usize;
                if script_len > vm::MAX_SCRIPT_SIZE {
                    return Err(ZkError::CorruptInput(
                        "tx script exceeds MAX_SCRIPT_SIZE".to_string(),
                    ));
                }
                let script = c.read_exact(script_len)?.to_vec();
                let expected_vm_state = c.read_exact(1)?[0];
                let expected_gas_femto = c.read_u128()?;
                txs.push(ZkTxExecution {
                    tx_hash,
                    gas_limit_datoshi,
                    script,
                    expected_vm_state,
                    expected_gas_femto,
                });
            }
            (exec_fee_factor, witness, txs)
        }
        _ => return Err(ZkError::CorruptInput("unsupported NZKI version".to_string())),
    };
    let mutations = decode_mutations_from(&mut c)?;
    if c.pos != bytes.len() {
        return Err(ZkError::CorruptInput(
            "trailing bytes in NZKI guest input".to_string(),
        ));
    }
    Ok(ZkGuestInput {
        block_hash,
        exec_fee_factor,
        witness,
        tx_executions,
        mutations,
    })
}

/// Strictly decodes an `NZKB` v1 multi-block chained batch frame.
pub fn decode_batch_input(bytes: &[u8]) -> Result<Vec<ZkGuestInput>, ZkError> {
    let mut c = Cursor::new(bytes);
    if c.read_exact(4)? != BATCH_INPUT_MAGIC {
        return Err(ZkError::CorruptInput("invalid NZKB magic".to_string()));
    }
    let version = c.read_exact(1)?[0];
    if version != BATCH_INPUT_VERSION {
        return Err(ZkError::CorruptInput("unsupported NZKB version".to_string()));
    }
    let count = c.read_u32()? as usize;
    if count == 0 || count > MAX_BATCH_BLOCKS {
        return Err(ZkError::CorruptInput(
            "NZKB batch block count must be 1..=64".to_string(),
        ));
    }
    let mut blocks = Vec::with_capacity(count);
    for _ in 0..count {
        let len = c.read_u32()? as usize;
        if len > MAX_BATCH_BLOCK_BYTES {
            return Err(ZkError::CorruptInput("NZKB block frame exceeds limit".to_string()));
        }
        let slice = c.read_exact(len)?;
        blocks.push(decode_guest_input(slice)?);
    }
    if c.pos != bytes.len() {
        return Err(ZkError::CorruptInput(
            "trailing bytes in NZKB batch input".to_string(),
        ));
    }
    Ok(blocks)
}

fn verify_block_scripts(input: &ZkGuestInput) -> Result<(UInt256, u128), ZkError> {
    if input.tx_executions.is_empty() {
        return Ok((UInt256::zero(), 0));
    }
    let mut concat = Vec::with_capacity(input.tx_executions.len() * 32);
    let mut total_gas = 0u128;
    for tx in &input.tx_executions {
        let res = execute_script(&tx.script, input.exec_fee_factor, tx.gas_limit_datoshi).map_err(
            |err| match err {
                VmVerifyError::UnsupportedOpcode(op) => {
                    ZkError::VmUnsupported(format!("unsupported NeoVM opcode {op:#04x}"))
                }
                VmVerifyError::ScriptTooLarge => {
                    ZkError::VmUnsupported("script exceeds MAX_SCRIPT_SIZE".to_string())
                }
            },
        )?;
        if res.vm_state != tx.expected_vm_state {
            return Err(ZkError::VmMismatch(format!(
                "vm_state mismatch: expected {}, got {}",
                tx.expected_vm_state, res.vm_state
            )));
        }
        if res.gas_consumed_femto != tx.expected_gas_femto {
            return Err(ZkError::VmMismatch(format!(
                "gas_femto mismatch: expected {}, got {}",
                tx.expected_gas_femto, res.gas_consumed_femto
            )));
        }
        total_gas = total_gas.saturating_add(res.gas_consumed_femto);
        let entry_hash = hash_tx_execution_entry(
            &tx.tx_hash,
            res.vm_state,
            res.gas_consumed_femto,
            &res.result_stack_hash,
        );
        concat.extend_from_slice(entry_hash.as_ref());
    }
    Ok((hash256(&concat), total_gas))
}

/// Verifies the content-addressed pre-state witness, applies all mutations
/// deterministically to the MPT, and returns the committed [`ZkPublicJournal`].
pub fn verify_and_apply_state_transition(
    input: &ZkGuestInput,
) -> Result<ZkPublicJournal, ZkError> {
    let mut store =
        WitnessNodeStore::from_node_bodies(&input.witness.nodes).map_err(ZkError::InvalidTrie)?;

    let empty_root = empty_root_hash();
    let mut root = if input.witness.pre_state_root.is_zero()
        || input.witness.pre_state_root == empty_root
    {
        MptNode::Empty
    } else {
        // Resolve the root eagerly so tampered/missing root witnesses fail closed
        // even when `mutations` is empty.
        store
            .resolve(input.witness.pre_state_root)
            .map_err(ZkError::MissingWitnessNode)?
    };

    for m in &input.mutations {
        let nibbles = to_nibbles(&m.key).map_err(ZkError::InvalidTrie)?;
        match &m.value {
            Some(val) => {
                if val.len() > mpt::MAX_VALUE_LENGTH {
                    return Err(ZkError::InvalidTrie("value exceeds MAX_VALUE_LENGTH".to_string()));
                }
                put_node(&mut store, &mut root, &nibbles, val.clone(), 0).map_err(|e| match e {
                    MptVerifyError::MissingNode(h) => ZkError::MissingWitnessNode(h),
                    MptVerifyError::Invalid(s) => ZkError::InvalidTrie(s),
                })?;
            }
            None => {
                let _ = delete_node(&mut store, &mut root, &nibbles, 0).map_err(|e| match e {
                    MptVerifyError::MissingNode(h) => ZkError::MissingWitnessNode(h),
                    MptVerifyError::Invalid(s) => ZkError::InvalidTrie(s),
                })?;
            }
        }
    }

    let post_state_root = root.hash().map_err(ZkError::InvalidTrie)?;
    let _ = hash256(&[]); // Anchor pure-Rust SHA256 symbol cleanly in guest check.

    Ok(ZkPublicJournal {
        pre_state_root: input.witness.pre_state_root,
        post_state_root,
        block_hash: input.block_hash,
        mutation_count: input.mutations.len() as u32,
        resolved_nodes_count: store.resolved_count().min(u64::from(u32::MAX)) as u32,
    })
}

/// Verifies a single block including its in-circuit NeoVM script executions and
/// MPT state transition, returning an [`ZkPublicJournalV2`].
pub fn verify_and_apply_block_v2(input: &ZkGuestInput) -> Result<ZkPublicJournalV2, ZkError> {
    let (tx_exec_root, total_gas) = verify_block_scripts(input)?;
    let mpt_journal = verify_and_apply_state_transition(input)?;
    Ok(ZkPublicJournalV2 {
        mode: JOURNAL_MODE_BLOCK_V2,
        pre_state_root: mpt_journal.pre_state_root,
        post_state_root: mpt_journal.post_state_root,
        last_block_hash: mpt_journal.block_hash,
        tx_exec_root,
        block_count: 1,
        tx_count: input.tx_executions.len() as u32,
        total_gas_femto: total_gas.min(u128::from(u64::MAX)) as u64,
        mutation_count: mpt_journal.mutation_count,
        resolved_nodes_count: mpt_journal.resolved_nodes_count,
    })
}

/// Verifies a contiguous multi-block chain (`NZKB` v1), enforcing
/// `blocks[i].witness.pre_state_root == blocks[i-1].post_state_root` in-circuit.
pub fn verify_batch_transition(blocks: &[ZkGuestInput]) -> Result<ZkPublicJournalV2, ZkError> {
    if blocks.is_empty() || blocks.len() > MAX_BATCH_BLOCKS {
        return Err(ZkError::CorruptInput(
            "NZKB batch block count must be 1..=64".to_string(),
        ));
    }
    let first_pre = blocks[0].witness.pre_state_root;
    let mut prev_post = first_pre;
    let mut chained_tx_root = UInt256::zero();
    let mut last_block_hash = UInt256::zero();
    let mut total_txs = 0u32;
    let mut total_gas = 0u128;
    let mut total_muts = 0u32;
    let mut total_nodes = 0u32;

    for (idx, block) in blocks.iter().enumerate() {
        if idx > 0 && block.witness.pre_state_root != prev_post {
            return Err(ZkError::ChainRootMismatch {
                block_index: idx as u32,
                expected: prev_post,
                actual: block.witness.pre_state_root,
            });
        }
        let j = verify_and_apply_block_v2(block)?;
        prev_post = j.post_state_root;
        last_block_hash = j.last_block_hash;
        total_txs = total_txs.saturating_add(j.tx_count);
        total_gas = total_gas.saturating_add(u128::from(j.total_gas_femto));
        total_muts = total_muts.saturating_add(j.mutation_count);
        total_nodes = total_nodes.saturating_add(j.resolved_nodes_count);
        if j.tx_count > 0 {
            let mut pair = [0u8; 64];
            pair[0..32].copy_from_slice(chained_tx_root.as_ref());
            pair[32..64].copy_from_slice(j.tx_exec_root.as_ref());
            chained_tx_root = hash256(&pair);
        }
    }

    Ok(ZkPublicJournalV2 {
        mode: JOURNAL_MODE_BATCH,
        pre_state_root: first_pre,
        post_state_root: prev_post,
        last_block_hash,
        tx_exec_root: chained_tx_root,
        block_count: blocks.len() as u32,
        tx_count: total_txs,
        total_gas_femto: total_gas.min(u128::from(u64::MAX)) as u64,
        mutation_count: total_muts,
        resolved_nodes_count: total_nodes,
    })
}

/// Top-level guest entry point for legacy `NZKI` v1 frames (112-byte journal).
pub fn prove_transition(raw_input: &[u8]) -> Result<[u8; JOURNAL_ENCODED_LEN], ZkError> {
    let input = decode_guest_input(raw_input)?;
    let journal = verify_and_apply_state_transition(&input)?;
    Ok(journal.encode())
}

/// Unified guest entry point dispatching `NZKI` v1 (112B `NZKJ` v1),
/// `NZKI` v2 (160B `NZKJ` v2 with NeoVM script verification), and `NZKB` v1
/// (160B `NZKJ` v2 multi-block chained proofs).
pub fn prove_any_transition(raw_input: &[u8]) -> Result<Vec<u8>, ZkError> {
    if raw_input.len() < 5 {
        return Err(ZkError::CorruptInput("truncated guest input header".to_string()));
    }
    match (&raw_input[0..4], raw_input[4]) {
        (b"NZKI", GUEST_INPUT_VERSION_V1) => Ok(prove_transition(raw_input)?.to_vec()),
        (b"NZKI", GUEST_INPUT_VERSION_V2) => {
            let input = decode_guest_input(raw_input)?;
            Ok(verify_and_apply_block_v2(&input)?.encode().to_vec())
        }
        (b"NZKB", BATCH_INPUT_VERSION) => {
            let blocks = decode_batch_input(raw_input)?;
            Ok(verify_batch_transition(&blocks)?.encode().to_vec())
        }
        _ => Err(ZkError::CorruptInput(
            "unrecognized guest frame magic or version".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn guest_verifies_empty_to_populated_and_delete_back_to_empty_root() {
        let empty = empty_root_hash();
        let input = ZkGuestInput {
            block_hash: UInt256::from([0x11; 32]),
            exec_fee_factor: 30,
            witness: WitnessFrame {
                pre_state_root: empty,
                nodes: Vec::new(),
                ledger_entries: Vec::new(),
            },
            tx_executions: Vec::new(),
            mutations: vec![
                StateMutation {
                    key: vec![0x01, 0x02],
                    value: Some(vec![0xAA, 0xBB]),
                },
                StateMutation {
                    key: vec![0x01, 0x03],
                    value: Some(vec![0xCC]),
                },
            ],
        };
        let wire = encode_guest_input(&input).expect("encode");
        let journal_bytes = prove_transition(&wire).expect("prove");
        let journal = ZkPublicJournal::decode(&journal_bytes).expect("decode journal");
        assert_eq!(journal.pre_state_root, empty);
        assert_ne!(journal.post_state_root, empty);
        assert_eq!(journal.mutation_count, 2);

        // Rebuild witness from the exact serialized nodes produced by the same MPT transitions.
        let mut store = WitnessNodeStore::default();
        let mut root = MptNode::Empty;
        for m in &input.mutations {
            let nib = to_nibbles(&m.key).unwrap();
            put_node(&mut store, &mut root, &nib, m.value.clone().unwrap(), 0).unwrap();
        }
        assert_eq!(root.hash().unwrap(), journal.post_state_root);

        // Collect canonical bodies and delete both keys -> must return exact `empty_root_hash()`.
        let mut bodies = Vec::new();
        fn collect(node: &MptNode, out: &mut Vec<Vec<u8>>) {
            let (body, _) = node.encode_and_hash().unwrap();
            if !body.is_empty() {
                out.push(body);
            }
            match node {
                MptNode::Branch(children) => {
                    for c in children.iter() {
                        if !c.is_empty() {
                            collect(c, out);
                        }
                    }
                }
                MptNode::Extension { next, .. } => collect(next, out),
                _ => {}
            }
        }
        collect(&root, &mut bodies);

        let delete_input = ZkGuestInput {
            block_hash: UInt256::from([0x22; 32]),
            exec_fee_factor: 30,
            witness: WitnessFrame {
                pre_state_root: journal.post_state_root,
                nodes: bodies,
                ledger_entries: Vec::new(),
            },
            tx_executions: Vec::new(),
            mutations: vec![
                StateMutation {
                    key: vec![0x01, 0x02],
                    value: None,
                },
                StateMutation {
                    key: vec![0x01, 0x03],
                    value: None,
                },
            ],
        };
        let del_journal = verify_and_apply_state_transition(&delete_input).expect("delete prove");
        assert_eq!(del_journal.post_state_root, empty);

        // Tampered witness must fail closed with MissingWitnessNode.
        let mut bad = delete_input;
        bad.witness.nodes[0][0] ^= 0xFF;
        assert!(verify_and_apply_state_transition(&bad).is_err());
    }

    #[test]
    fn guest_handles_extension_non_collapse_prefix_keys_and_empty_mutations() {
        fn collect(node: &MptNode, out: &mut Vec<Vec<u8>>) {
            let (body, _) = node.encode_and_hash().unwrap();
            if !body.is_empty() {
                out.push(body);
            }
            match node {
                MptNode::Branch(children) => {
                    for c in children.iter() {
                        if !c.is_empty() {
                            collect(c, out);
                        }
                    }
                }
                MptNode::Extension { next, .. } => collect(next, out),
                _ => {}
            }
        }

        let mut store = WitnessNodeStore::default();
        let mut root = MptNode::Empty;
        // Shared prefix [0xAA, 0xBB] forms an Extension over a 3-way Branch (0x01, 0x02, 0x03)
        // plus a prefix leaf at slot 16 ([0xAA, 0xBB]).
        let initial = [
            (vec![0xAA, 0xBB, 0x01], vec![1]),
            (vec![0xAA, 0xBB, 0x02], vec![2]),
            (vec![0xAA, 0xBB, 0x03], vec![3]),
            (vec![0xAA, 0xBB], vec![4]),
        ];
        for (k, v) in &initial {
            put_node(&mut store, &mut root, &to_nibbles(k).unwrap(), v.clone(), 0).unwrap();
        }
        let pre_root = root.hash().unwrap();
        let mut witness_nodes = Vec::new();
        collect(&root, &mut witness_nodes);

        // No-op mutation list still verifies pre_root eagerly and rejects empty witness.
        let noop_ok = ZkGuestInput {
            block_hash: UInt256::from([0x33; 32]),
            exec_fee_factor: 30,
            witness: WitnessFrame {
                pre_state_root: pre_root,
                nodes: witness_nodes.clone(),
                ledger_entries: Vec::new(),
            },
            tx_executions: Vec::new(),
            mutations: Vec::new(),
        };
        let noop_journal = verify_and_apply_state_transition(&noop_ok).expect("noop ok");
        assert_eq!(noop_journal.pre_state_root, pre_root);
        assert_eq!(noop_journal.post_state_root, pre_root);

        let noop_missing = ZkGuestInput {
            witness: WitnessFrame {
                pre_state_root: pre_root,
                nodes: Vec::new(),
                ledger_entries: Vec::new(),
            },
            ..noop_ok
        };
        assert_eq!(
            verify_and_apply_state_transition(&noop_missing),
            Err(ZkError::MissingWitnessNode(pre_root))
        );

        // Deleting one of three branch children under an Extension MUST keep the Branch intact
        // (regression test for the fixed `Extension` merge bug).
        let mutations = vec![
            StateMutation {
                key: vec![0xAA, 0xBB, 0x01],
                value: None,
            },
            StateMutation {
                key: vec![0xAA, 0xBB],
                value: None,
            },
            StateMutation {
                key: vec![0xAA, 0xBB, 0x02],
                value: Some(vec![20, 21]),
            },
        ];
        let mut expected_root = root;
        for m in &mutations {
            let nib = to_nibbles(&m.key).unwrap();
            match &m.value {
                Some(v) => put_node(&mut store, &mut expected_root, &nib, v.clone(), 0).unwrap(),
                None => {
                    let _ = delete_node(&mut store, &mut expected_root, &nib, 0).unwrap();
                }
            }
        }
        let expected_hash = expected_root.hash().unwrap();

        let guest_in = ZkGuestInput {
            block_hash: UInt256::from([0x44; 32]),
            exec_fee_factor: 30,
            witness: WitnessFrame {
                pre_state_root: pre_root,
                nodes: witness_nodes,
                ledger_entries: Vec::new(),
            },
            tx_executions: Vec::new(),
            mutations,
        };
        let raw = encode_guest_input(&guest_in).expect("encode");
        let journal_raw = prove_transition(&raw).expect("prove");
        let decoded = ZkPublicJournal::decode(&journal_raw).expect("decode");
        assert_eq!(decoded.post_state_root, expected_hash);
        assert_eq!(decoded.mutation_count, 3);
        assert!(decoded.resolved_nodes_count > 0);

        // Reject corrupt reserved byte in journal.
        let mut bad_journal = journal_raw;
        bad_journal[5] = 1;
        assert!(ZkPublicJournal::decode(&bad_journal).is_err());

        // Reject trailing bytes in NZKI input.
        let mut bad_raw = raw;
        bad_raw.push(0x00);
        assert!(prove_transition(&bad_raw).is_err());
    }

    #[test]
    fn vm_and_nzki_v2_and_nzkb_batch_verify_and_fail_closed() {
        // 1. MainNet Block 1 script: PUSH1; PUSH1; ADD; RET at exec_fee_factor=30 -> 300_000 femtoGAS.
        let add_script = vec![0x11, 0x11, 0x9E, 0x40];
        let res = execute_script(&add_script, 30, 1_000_000).expect("exec add");
        assert_eq!(res.vm_state, vm::VM_STATE_HALT);
        assert_eq!(res.gas_consumed_femto, 300_000);

        // 2. Loop summing 1..=5 via INITSLOT + LDLOC/STLOC + INC + JMPLE.
        // locals: 0=sum(0), 1=i(1). Loop adds i to sum, increments i, jumps while i <= 5.
        let loop_script = vec![
            0x57, 0x02, 0x00, // INITSLOT 2 locals, 0 args
            0x10, 0x70,       // PUSH0; STLOC0 (sum=0)
            0x11, 0x71,       // PUSH1; STLOC1 (i=1)
            // loop @7:
            0x68, 0x69, 0x9E, 0x70, // LDLOC0; LDLOC1; ADD; STLOC0
            0x69, 0x9C, 0x71,       // LDLOC1; INC; STLOC1
            0x69, 0x15, 0x32, 0xF7, // LDLOC1; PUSH5; JMPLE -9 (back to @7)
            0x68, 0x40,             // LDLOC0; RET
        ];
        let loop_res = execute_script(&loop_script, 30, 1_000_000).expect("exec loop");
        assert_eq!(loop_res.vm_state, vm::VM_STATE_HALT);
        assert!(loop_res.gas_consumed_femto > 0);
        // Result stack must equal `[Integer(15)]`.
        let expected_15 = execute_script(&[0x1F, 0x40], 30, 1_000).expect("push15");
        assert_eq!(loop_res.result_stack_hash, expected_15.result_stack_hash);

        // 3. CALL / RET with arg passing, plus div-zero FAULT, out-of-gas FAULT, and SYSCALL fail-closed.
        let call_script = vec![
            0x13, 0x14, // PUSH3; PUSH4
            0x34, 0x03, // CALL +3 (to @5)
            0x40,       // RET
            0x9E, 0x40, // ADD; RET (@5)
        ];
        let call_res = execute_script(&call_script, 30, 1_000_000).expect("exec call");
        let expected_7 = execute_script(&[0x17, 0x40], 30, 1_000).expect("push7");
        assert_eq!(call_res.vm_state, vm::VM_STATE_HALT);
        assert_eq!(call_res.result_stack_hash, expected_7.result_stack_hash);

        assert_eq!(
            execute_script(&[0x11, 0x10, 0xA1, 0x40], 30, 1_000_000)
                .expect("div0")
                .vm_state,
            vm::VM_STATE_FAULT
        );
        assert_eq!(
            execute_script(&[0x11, 0x11, 0x9E, 0x40], 30, 0)
                .expect("oog")
                .vm_state,
            vm::VM_STATE_FAULT
        );
        assert_eq!(
            execute_script(&[0x41, 0x00, 0x00, 0x00, 0x00], 30, 1_000_000),
            Err(VmVerifyError::UnsupportedOpcode(0x41))
        );

        // 4. NZKI v2 single-block proof + VmMismatch rejection.
        let empty = empty_root_hash();
        let b1 = ZkGuestInput {
            block_hash: UInt256::from([0xA1; 32]),
            exec_fee_factor: 30,
            witness: WitnessFrame {
                pre_state_root: empty,
                nodes: Vec::new(),
                ledger_entries: Vec::new(),
            },
            tx_executions: vec![ZkTxExecution {
                tx_hash: UInt256::from([0xB1; 32]),
                gas_limit_datoshi: 1_000_000,
                script: add_script.clone(),
                expected_vm_state: vm::VM_STATE_HALT,
                expected_gas_femto: 300_000,
            }],
            mutations: vec![StateMutation {
                key: vec![0x01, 0x02],
                value: Some(vec![0xDE, 0xAD]),
            }],
        };
        let b1_wire = encode_guest_input_v2(&b1).expect("encode v2");
        let j1_bytes = prove_any_transition(&b1_wire).expect("prove v2");
        assert_eq!(j1_bytes.len(), JOURNAL_V2_ENCODED_LEN);
        let AnyZkPublicJournal::V2(j1) = AnyZkPublicJournal::decode(&j1_bytes).expect("decode v2")
        else {
            panic!("expected V2 journal");
        };
        assert_eq!(j1.mode, JOURNAL_MODE_BLOCK_V2);
        assert_eq!(j1.tx_count, 1);
        assert_eq!(j1.total_gas_femto, 300_000);

        let mut bad_gas = b1.clone();
        bad_gas.tx_executions[0].expected_gas_femto = 300_001;
        let bad_gas_wire = encode_guest_input_v2(&bad_gas).expect("encode bad gas");
        assert!(matches!(
            prove_any_transition(&bad_gas_wire),
            Err(ZkError::VmMismatch(_))
        ));

        // 5. NZKB v1 two-block chained proof + ChainRootMismatch rejection.
        let mut store = WitnessNodeStore::default();
        let mut root_after_b1 = MptNode::Empty;
        put_node(
            &mut store,
            &mut root_after_b1,
            &to_nibbles(&[0x01, 0x02]).unwrap(),
            vec![0xDE, 0xAD],
            0,
        )
        .unwrap();
        let mut b2_nodes = Vec::new();
        fn collect(node: &MptNode, out: &mut Vec<Vec<u8>>) {
            let (body, _) = node.encode_and_hash().unwrap();
            if !body.is_empty() {
                out.push(body);
            }
            match node {
                MptNode::Branch(ch) => {
                    for c in ch.iter() {
                        if !c.is_empty() {
                            collect(c, out);
                        }
                    }
                }
                MptNode::Extension { next, .. } => collect(next, out),
                _ => {}
            }
        }
        collect(&root_after_b1, &mut b2_nodes);
        let b2 = ZkGuestInput {
            block_hash: UInt256::from([0xA2; 32]),
            exec_fee_factor: 30,
            witness: WitnessFrame {
                pre_state_root: j1.post_state_root,
                nodes: b2_nodes,
                ledger_entries: Vec::new(),
            },
            tx_executions: vec![ZkTxExecution {
                tx_hash: UInt256::from([0xB2; 32]),
                gas_limit_datoshi: 1_000_000,
                script: call_script,
                expected_vm_state: vm::VM_STATE_HALT,
                expected_gas_femto: call_res.gas_consumed_femto,
            }],
            mutations: vec![StateMutation {
                key: vec![0x01, 0x02],
                value: Some(vec![0xBE, 0xEF]),
            }],
        };
        let b2_wire = encode_guest_input_v2(&b2).expect("encode b2");
        let batch_wire = encode_batch_input(&[b1_wire.clone(), b2_wire]).expect("encode batch");
        let jb_bytes = prove_any_transition(&batch_wire).expect("prove batch");
        let AnyZkPublicJournal::V2(jb) = AnyZkPublicJournal::decode(&jb_bytes).expect("decode jb")
        else {
            panic!("expected V2 batch journal");
        };
        assert_eq!(jb.mode, JOURNAL_MODE_BATCH);
        assert_eq!(jb.block_count, 2);
        assert_eq!(jb.tx_count, 2);
        assert_eq!(jb.pre_state_root, empty);
        assert_eq!(jb.last_block_hash, UInt256::from([0xA2; 32]));
        assert_eq!(jb.total_gas_femto, (300_000 + call_res.gas_consumed_femto) as u64);

        let mut broken_b2 = b2;
        broken_b2.witness.pre_state_root = empty;
        let broken_wire = encode_guest_input_v2(&broken_b2).expect("encode broken");
        let bad_batch = encode_batch_input(&[b1_wire, broken_wire]).expect("encode bad batch");
        assert!(matches!(
            prove_any_transition(&bad_batch),
            Err(ZkError::ChainRootMismatch { block_index: 1, .. })
        ));
    }

    #[test]
    fn assertmsg_validates_utf8_and_primitive_or_null_message_even_when_true() {
        // PUSH1; PUSHDATA1 2 "ok"; ASSERTMSG; RET -> HALT
        let ok_res = vm::execute_script(&[0x11, 0x0C, 0x02, b'o', b'k', 0xE1, 0x40], 30, 1_000_000)
            .expect("ok assertmsg");
        assert_eq!(ok_res.vm_state, vm::VM_STATE_HALT);

        // PUSH1; PUSHNULL; ASSERTMSG; RET -> HALT
        let null_res =
            vm::execute_script(&[0x11, 0x0B, 0xE1, 0x40], 30, 1_000_000).expect("null assertmsg");
        assert_eq!(null_res.vm_state, vm::VM_STATE_HALT);

        // PUSH1; PUSHDATA1 1 0xFF (invalid UTF-8); ASSERTMSG; RET -> FAULT
        let bad_utf8 = vm::execute_script(&[0x11, 0x0C, 0x01, 0xFF, 0xE1, 0x40], 30, 1_000_000)
            .expect("bad utf8 assertmsg");
        assert_eq!(bad_utf8.vm_state, vm::VM_STATE_FAULT);

        // PUSH1; NEWARRAY0 (0xC2); ASSERTMSG; RET -> FAULT
        let bad_compound = vm::execute_script(&[0x11, 0xC2, 0xE1, 0x40], 30, 1_000_000)
            .expect("compound assertmsg");
        assert_eq!(bad_compound.vm_state, vm::VM_STATE_FAULT);
    }
}
