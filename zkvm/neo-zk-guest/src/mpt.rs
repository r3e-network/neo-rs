//! Canonical `no_std` + `alloc` Neo N3 Merkle Patricia Trie (MPT) node codec,
//! content-addressed witness resolver, and deterministic state-transition applier.
//!
//! Matches `neo-cryptography::mpt_trie::{Node, Trie}` and Neo C# `v3.11.3`
//! `Neo.Cryptography.MPTTrie` encoding and hashing rules bit-for-bit:
//! - `BranchNode` (`0x00`): 17 child slots, each encoded as `Empty` (`0x04`) or
//!   `HashNode` (`0x03 || hash256`).
//! - `ExtensionNode` (`0x01`): `var_bytes(raw_nibbles) || child`.
//! - `LeafNode` (`0x02`): `var_bytes(value)`.
//! - `HashNode` (`0x03`): 32-byte digest.
//! - `Empty` (`0x04`): empty sentinel.
//! - Node hash: `SHA256(SHA256(body_without_refcount))`.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use neo_primitives::UInt256;
use neo_primitives::codec::{BinaryWriter, MemoryReader};
use sha2::{Digest, Sha256};

/// Branch slot count (16 hex nibbles + slot 16 leaf value).
pub const BRANCH_CHILD_COUNT: usize = 17;
/// Index of the optional value child inside a branch node.
pub const BRANCH_VALUE_INDEX: usize = BRANCH_CHILD_COUNT - 1;
/// Maximum key length in nibbles (`(64 + sizeof(i32)) * 2`).
pub const MAX_KEY_LENGTH: usize = 136;
/// Maximum leaf value length (`u8::MAX * 514 + 5 + sizeof(bool)`).
pub const MAX_VALUE_LENGTH: usize = 131_076;
/// Maximum recursive trie depth (`MAX_KEY_LENGTH * 2 + 4`).
pub const MAX_MPT_DEPTH: usize = MAX_KEY_LENGTH * 2 + 4;

const TYPE_BRANCH: u8 = 0x00;
const TYPE_EXTENSION: u8 = 0x01;
const TYPE_LEAF: u8 = 0x02;
const TYPE_HASH: u8 = 0x03;
const TYPE_EMPTY: u8 = 0x04;

/// Computes Neo N3 `Hash256(data) = SHA256(SHA256(data))` using pure Rust `sha2`.
#[must_use]
pub fn hash256(data: &[u8]) -> UInt256 {
    let first = Sha256::digest(data);
    let second = Sha256::digest(first);
    let mut raw = [0u8; 32];
    raw.copy_from_slice(&second);
    UInt256::from(raw)
}

/// Returns the canonical empty MPT root hash (`Hash256([0x04])`).
#[must_use]
pub fn empty_root_hash() -> UInt256 {
    hash256(&[TYPE_EMPTY])
}

/// Converts a raw storage key into high-nibble-first nibbles matching C# `Trie.ToNibbles`.
pub fn to_nibbles(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let len = bytes.len().saturating_mul(2);
    if len > MAX_KEY_LENGTH {
        return Err("MPT key nibble length exceeds MAX_KEY_LENGTH".to_string());
    }
    let mut out = Vec::with_capacity(len);
    for &b in bytes {
        out.push(b >> 4);
        out.push(b & 0x0F);
    }
    Ok(out)
}

/// In-memory Neo N3 MPT node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MptNode {
    /// Empty node (`0x04`).
    Empty,
    /// Unresolved hash reference (`0x03 || hash32`).
    Hash(UInt256),
    /// Leaf node carrying value bytes (`0x02 || var_bytes(value)`).
    Leaf(Vec<u8>),
    /// Extension node compressing a non-empty nibble prefix (`0x01 || var_bytes(key) || child`).
    Extension {
        /// Raw nibble sequence (`1` byte per nibble, non-empty).
        key: Vec<u8>,
        /// Next node (must be non-empty).
        next: Box<MptNode>,
    },
    /// Branch node with 16 nibble children + slot 16 value (`0x00 || 17 * child`).
    Branch(Box<[MptNode; BRANCH_CHILD_COUNT]>),
}

impl MptNode {
    /// Creates an empty 17-slot branch node.
    #[must_use]
    pub fn empty_branch() -> Self {
        Self::Branch(Box::new(core::array::from_fn(|_| Self::Empty)))
    }

    /// Returns `true` for [`Self::Empty`].
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    /// Strictly decodes a canonical witness MPT node body (without trailing refcount).
    pub fn decode_body(bytes: &[u8]) -> Result<Self, String> {
        let mut reader = MemoryReader::new(bytes);
        let node = Self::decode_from(&mut reader)?;
        if reader.remaining() != 0 {
            return Err("trailing bytes in MPT node body".to_string());
        }
        Ok(node)
    }

    fn decode_child(reader: &mut MemoryReader<'_>) -> Result<Self, String> {
        let tag = reader.read_byte().map_err(|_| "truncated MPT child tag")?;
        match tag {
            TYPE_EMPTY => Ok(Self::Empty),
            TYPE_HASH => {
                let raw = reader
                    .read_array::<32>()
                    .map_err(|_| "truncated MPT child hash")?;
                Ok(Self::Hash(UInt256::from(raw)))
            }
            _ => Err("MPT child must be Empty or HashNode".to_string()),
        }
    }

    fn decode_from(reader: &mut MemoryReader<'_>) -> Result<Self, String> {
        let tag = reader.read_byte().map_err(|_| "empty MPT node body")?;
        match tag {
            TYPE_EMPTY => Ok(Self::Empty),
            TYPE_HASH => {
                let raw = reader
                    .read_array::<32>()
                    .map_err(|_| "truncated MPT hash node")?;
                Ok(Self::Hash(UInt256::from(raw)))
            }
            TYPE_LEAF => {
                let val = reader
                    .read_var_bytes(MAX_VALUE_LENGTH)
                    .map_err(|_| "invalid MPT leaf value")?;
                Ok(Self::Leaf(val))
            }
            TYPE_EXTENSION => {
                let key = reader
                    .read_var_bytes(MAX_KEY_LENGTH)
                    .map_err(|_| "invalid MPT extension key")?;
                if key.is_empty() {
                    return Err("MPT extension node key cannot be empty".to_string());
                }
                if key.iter().any(|&nibble| nibble >= 16) {
                    return Err("MPT extension node key contains non-nibble byte (>= 16)".to_string());
                }
                let next = Self::decode_child(reader)?;
                Ok(Self::Extension {
                    key,
                    next: Box::new(next),
                })
            }
            TYPE_BRANCH => {
                let mut children: [Self; BRANCH_CHILD_COUNT] =
                    core::array::from_fn(|_| Self::Empty);
                for slot in &mut children {
                    *slot = Self::decode_child(reader)?;
                }
                Ok(Self::Branch(Box::new(children)))
            }
            _ => Err("unknown MPT node type byte".to_string()),
        }
    }

    /// Encodes the canonical body (without trailing refcount) and returns its `hash256`.
    pub fn encode_and_hash(&self) -> Result<(Vec<u8>, UInt256), String> {
        let mut writer = BinaryWriter::with_capacity(64);
        match self {
            Self::Empty => {
                writer.write_u8(TYPE_EMPTY).map_err(|_| "write empty")?;
            }
            Self::Hash(h) => {
                return Ok((Vec::new(), *h));
            }
            Self::Leaf(val) => {
                writer.write_u8(TYPE_LEAF).map_err(|_| "write leaf tag")?;
                writer
                    .write_var_bytes(val)
                    .map_err(|_| "write leaf value")?;
            }
            Self::Extension { key, next } => {
                writer
                    .write_u8(TYPE_EXTENSION)
                    .map_err(|_| "write ext tag")?;
                writer.write_var_bytes(key).map_err(|_| "write ext key")?;
                Self::write_child(&mut writer, next)?;
            }
            Self::Branch(children) => {
                writer
                    .write_u8(TYPE_BRANCH)
                    .map_err(|_| "write branch tag")?;
                for child in children.iter() {
                    Self::write_child(&mut writer, child)?;
                }
            }
        }
        let body = writer.into_bytes();
        let digest = hash256(&body);
        Ok((body, digest))
    }

    fn write_child(writer: &mut BinaryWriter, child: &Self) -> Result<(), String> {
        match child {
            Self::Empty => writer
                .write_u8(TYPE_EMPTY)
                .map_err(|_| "write child empty".to_string()),
            Self::Hash(h) => {
                writer.write_u8(TYPE_HASH).map_err(|_| "write hash tag".to_string())?;
                writer
                    .write_bytes(h.as_ref())
                    .map_err(|_| "write child hash".to_string())
            }
            other => {
                let (_, digest) = other.encode_and_hash()?;
                writer.write_u8(TYPE_HASH).map_err(|_| "write hash tag".to_string())?;
                writer
                    .write_bytes(digest.as_ref())
                    .map_err(|_| "write child digest".to_string())
            }
        }
    }

    /// Computes the canonical `hash256` of this node (resolving children recursively).
    pub fn hash(&self) -> Result<UInt256, String> {
        match self {
            Self::Hash(h) => Ok(*h),
            Self::Empty => Ok(empty_root_hash()),
            other => Ok(other.encode_and_hash()?.1),
        }
    }
}

/// Content-addressed read-only witness store keyed strictly by `hash256(body)`.
#[derive(Debug, Default)]
pub struct WitnessNodeStore {
    nodes: BTreeMap<[u8; 32], Vec<u8>>,
    resolved_count: u64,
}

impl WitnessNodeStore {
    /// Indexes all supplied node bodies solely by their computed `hash256`.
    pub fn from_node_bodies(bodies: &[Vec<u8>]) -> Result<Self, String> {
        let mut nodes = BTreeMap::new();
        for body in bodies {
            // Strictly validate node decoding up front so corrupt blobs never pass.
            let _ = MptNode::decode_body(body)?;
            let digest = hash256(body);
            nodes.insert(digest.to_array(), body.clone());
        }
        Ok(Self {
            nodes,
            resolved_count: 0,
        })
    }

    /// Returns the number of unique content-addressed nodes indexed.
    #[must_use]
    pub fn indexed_count(&self) -> usize {
        self.nodes.len()
    }

    /// Returns how many hash-node lookups resolved successfully.
    #[must_use]
    pub const fn resolved_count(&self) -> u64 {
        self.resolved_count
    }

    /// Resolves `hash` from the verified witness set, returning an error if absent.
    pub fn resolve(&mut self, hash: UInt256) -> Result<MptNode, UInt256> {
        let Some(body) = self.nodes.get(&hash.to_array()) else {
            return Err(hash);
        };
        let node = MptNode::decode_body(body).map_err(|_| hash)?;
        if matches!(node, MptNode::Hash(_)) {
            return Err(hash);
        }
        self.resolved_count = self.resolved_count.saturating_add(1);
        Ok(node)
    }
}

/// Error returned by stateless MPT verification or mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MptVerifyError {
    /// Required node digest missing from the supplied witness.
    MissingNode(UInt256),
    /// Invalid node body, key length, or depth breach.
    Invalid(String),
}

fn resolve_if_hash(node: &mut MptNode, store: &mut WitnessNodeStore) -> Result<(), MptVerifyError> {
    if let MptNode::Hash(h) = *node {
        *node = store.resolve(h).map_err(MptVerifyError::MissingNode)?;
    }
    Ok(())
}

/// Inserts or updates `path` (nibbles) to `value` under `node`.
pub fn put_node(
    store: &mut WitnessNodeStore,
    node: &mut MptNode,
    path: &[u8],
    value: Vec<u8>,
    depth: usize,
) -> Result<(), MptVerifyError> {
    if depth > MAX_MPT_DEPTH {
        return Err(MptVerifyError::Invalid("MPT put depth exceeded".to_string()));
    }
    resolve_if_hash(node, store)?;

    match core::mem::replace(node, MptNode::Empty) {
        MptNode::Empty => {
            if path.is_empty() {
                *node = MptNode::Leaf(value);
            } else {
                *node = MptNode::Extension {
                    key: path.to_vec(),
                    next: Box::new(MptNode::Leaf(value)),
                };
            }
            Ok(())
        }
        MptNode::Leaf(old_val) => {
            if path.is_empty() {
                *node = MptNode::Leaf(value);
            } else {
                let mut branch = MptNode::empty_branch();
                if let MptNode::Branch(ref mut children) = branch {
                    children[BRANCH_VALUE_INDEX] = MptNode::Leaf(old_val);
                    put_node(
                        store,
                        &mut children[usize::from(path[0])],
                        &path[1..],
                        value,
                        depth + 1,
                    )?;
                }
                *node = branch;
            }
            Ok(())
        }
        MptNode::Extension { key, mut next } => {
            let mut common = 0usize;
            while common < key.len() && common < path.len() && key[common] == path[common] {
                common += 1;
            }
            if common == key.len() {
                put_node(store, &mut next, &path[common..], value, depth + 1)?;
                *node = MptNode::Extension { key, next };
                return Ok(());
            }

            let mut branch = MptNode::empty_branch();
            if let MptNode::Branch(ref mut children) = branch {
                // Place remaining tail of the existing extension under `key[common]`.
                if common + 1 == key.len() {
                    children[usize::from(key[common])] = *next;
                } else {
                    children[usize::from(key[common])] = MptNode::Extension {
                        key: key[common + 1..].to_vec(),
                        next,
                    };
                }
                // Place the new value at `path[common..]` (or slot 16 if exhausted).
                if common == path.len() {
                    children[BRANCH_VALUE_INDEX] = MptNode::Leaf(value);
                } else {
                    put_node(
                        store,
                        &mut children[usize::from(path[common])],
                        &path[common + 1..],
                        value,
                        depth + 1,
                    )?;
                }
            }
            if common == 0 {
                *node = branch;
            } else {
                *node = MptNode::Extension {
                    key: key[..common].to_vec(),
                    next: Box::new(branch),
                };
            }
            Ok(())
        }
        MptNode::Branch(mut children) => {
            let idx = if path.is_empty() {
                BRANCH_VALUE_INDEX
            } else {
                usize::from(path[0])
            };
            let tail = if path.is_empty() { path } else { &path[1..] };
            put_node(store, &mut children[idx], tail, value, depth + 1)?;
            *node = MptNode::Branch(children);
            Ok(())
        }
        MptNode::Hash(_) => Err(MptVerifyError::Invalid("unresolved hash node".to_string())),
    }
}

/// Deletes `path` (nibbles) under `node`, matching Neo N3 branch-collapse rules.
/// Returns `true` if a leaf was actually removed.
pub fn delete_node(
    store: &mut WitnessNodeStore,
    node: &mut MptNode,
    path: &[u8],
    depth: usize,
) -> Result<bool, MptVerifyError> {
    if depth > MAX_MPT_DEPTH {
        return Err(MptVerifyError::Invalid("MPT delete depth exceeded".to_string()));
    }
    resolve_if_hash(node, store)?;

    match node {
        MptNode::Empty => Ok(false),
        MptNode::Leaf(_) => {
            if path.is_empty() {
                *node = MptNode::Empty;
                Ok(true)
            } else {
                Ok(false)
            }
        }
        MptNode::Extension { key, next } => {
            if !path.starts_with(key.as_slice()) {
                return Ok(false);
            }
            let consumed = key.len();
            if !delete_node(store, next, &path[consumed..], depth + 1)? {
                return Ok(false);
            }
            if next.is_empty() {
                *node = MptNode::Empty;
                return Ok(true);
            }
            resolve_if_hash(next, store)?;
            if matches!(next.as_ref(), MptNode::Extension { .. })
                && let MptNode::Extension {
                    key: child_key,
                    next: child_next,
                } = core::mem::replace(next.as_mut(), MptNode::Empty)
            {
                key.extend_from_slice(&child_key);
                *next = child_next;
            }
            Ok(true)
        }
        MptNode::Branch(children) => {
            let idx = if path.is_empty() {
                BRANCH_VALUE_INDEX
            } else {
                usize::from(path[0])
            };
            if children[idx].is_empty() {
                return Ok(false);
            }
            let tail = if path.is_empty() { path } else { &path[1..] };
            if !delete_node(store, &mut children[idx], tail, depth + 1)? {
                return Ok(false);
            }

            let mut found = [0usize; 2];
            let mut count = 0usize;
            for (i, slot) in children.iter().enumerate() {
                if !slot.is_empty() {
                    found[count] = i;
                    count += 1;
                    if count > 1 {
                        return Ok(true);
                    }
                }
            }
            if count == 0 {
                *node = MptNode::Empty;
                return Ok(true);
            }
            let last_idx = found[0];
            let mut last_child = core::mem::replace(&mut children[last_idx], MptNode::Empty);
            if last_idx == BRANCH_VALUE_INDEX {
                *node = last_child;
                return Ok(true);
            }
            resolve_if_hash(&mut last_child, store)?;
            match last_child {
                MptNode::Extension { mut key, next } => {
                    key.insert(0, last_idx as u8);
                    *node = MptNode::Extension { key, next };
                }
                other => {
                    let key = alloc::vec![last_idx as u8];
                    *node = MptNode::Extension {
                        key,
                        next: Box::new(other),
                    };
                }
            }
            Ok(true)
        }
        MptNode::Hash(_) => Err(MptVerifyError::Invalid("unresolved hash node".to_string())),
    }
}
