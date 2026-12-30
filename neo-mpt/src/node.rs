pub(crate) mod codec;
mod hash;
#[cfg(test)]
mod tests;

use super::error::{MptError, MptResult};
use super::node_type::NodeType;
use neo_primitives::UInt256;
use smallvec::SmallVec;
use std::mem;
use std::sync::{Arc, OnceLock};

const MAX_STORAGE_KEY_SIZE: usize = 64;
/// Maximum raw key byte length in the MPT (`4 B TemporaryStorage id + 1 B prefix + 8 B validTill + 4 B contract id + 64 B key = 81 B`,
/// matching Neo `v3.11.6` `MPTTrie.Node.MaxKeyLength`).
const MAX_RAW_KEY_BYTES: usize = mem::size_of::<i32>()
    + 1
    + mem::size_of::<u64>()
    + mem::size_of::<i32>()
    + MAX_STORAGE_KEY_SIZE;
/// Maximum MPT leaf value byte length matching C# `Neo.Cryptography.MPTTrie.Node.MaxValueLength`
/// (`byte.MaxValue * 514 + 5`, i.e. `131_070 + 5` bytes).
const MAX_STORAGE_VALUE_SIZE: usize = u8::MAX as usize * 514 + 5;

/// Total number of children supported by a branch node (16 nibbles + value).
pub const BRANCH_CHILD_COUNT: usize = 17;
/// Index used by branch nodes to store their value.
pub const BRANCH_VALUE_INDEX: usize = BRANCH_CHILD_COUNT - 1;
/// Maximum key length when expressed as nibbles (`162` nibbles = `81` raw bytes,
/// matching Neo `v3.11.6` `MPTTrie.Node.MaxKeyLength`).
pub const MAX_KEY_LENGTH: usize = MAX_RAW_KEY_BYTES * 2;
/// Maximum value length supported by the trie (`MaxStorageValueSize + sizeof(bool)` = `131_076`,
/// matching C# `Trie.MaxValueLength`).
pub const MAX_VALUE_LENGTH: usize = MAX_STORAGE_VALUE_SIZE + mem::size_of::<bool>();
/// Maximum deserialization recursion depth (key nibble count plus bounded headroom).
pub const MAX_NODE_DESERIALIZE_DEPTH: usize = MAX_KEY_LENGTH + 16;

/// Inline-capable extension nibble key (`<= 16` nibbles stored inline with the
/// exact same 24-byte stack footprint as `Vec<u8>`).
pub(super) type ExtensionKey = SmallVec<[u8; 16]>;

#[derive(Debug)]
pub(super) enum NodeBody {
    Empty,
    Hash(UInt256),
    Leaf(Vec<u8>),
    Extension {
        key: ExtensionKey,
        next: Option<Arc<Node>>,
    },
    Branch(Box<[Option<Arc<Node>>; BRANCH_CHILD_COUNT]>),
}

/// Merkle Patricia trie node.
///
/// This mirrors the behaviour of `Neo.Cryptography.MPTTrie.Node` from the C# reference
/// implementation and provides identical serialization semantics.
///
/// Uses `Arc<Node>` for children to enable structural sharing and reduce cloning overhead.
#[derive(Debug)]
pub struct Node {
    /// The type of this trie node (branch, extension, leaf, hash, or empty).
    pub node_type: NodeType,
    /// Whether this node has been created or mutated in memory and not yet flushed to `MptCache`.
    pub(super) dirty: bool,
    /// Reference count tracking how many parents point to this node.
    pub reference: u32,
    /// Cached node hash (without reference suffix). Stored inline without extra heap allocation.
    /// Uses a lock-free [`OnceLock`] because a clean node's hash is write-once and read
    /// on every clean-child traversal in the MPT flush hot path.
    pub(super) cached_hash: OnceLock<UInt256>,
    /// Variant-specific payload.
    pub(super) body: NodeBody,
}

#[inline]
fn clone_cached_hash(hash: Option<UInt256>) -> OnceLock<UInt256> {
    let lock = OnceLock::new();
    if let Some(hash) = hash {
        let _ = lock.set(hash);
    }
    lock
}

impl Default for Node {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for Node {
    /// Clone the node with structural sharing of subtrees.
    ///
    /// Instead of deep-cloning children, this clones the Arc pointers,
    /// enabling O(1) subtree sharing while the data itself remains immutable.
    fn clone(&self) -> Self {
        match &self.body {
            NodeBody::Empty => Self::new(),
            NodeBody::Hash(hash) => Self {
                node_type: NodeType::HashNode,
                dirty: false,
                reference: self.reference,
                cached_hash: OnceLock::new(),
                body: NodeBody::Hash(*hash),
            },
            NodeBody::Branch(children) => {
                let cloned_hash = self.cached_hash.get().copied();
                Self {
                    node_type: self.node_type,
                    dirty: self.dirty,
                    reference: self.reference,
                    cached_hash: clone_cached_hash(cloned_hash),
                    body: NodeBody::Branch(Box::new(std::array::from_fn(|i| {
                        children[i].as_ref().map(Arc::clone)
                    }))),
                }
            }
            NodeBody::Extension { key, next } => {
                let cloned_hash = self.cached_hash.get().copied();
                Self {
                    node_type: self.node_type,
                    dirty: self.dirty,
                    reference: self.reference,
                    cached_hash: clone_cached_hash(cloned_hash),
                    body: NodeBody::Extension {
                        key: key.clone(),
                        next: next.as_ref().map(Arc::clone),
                    },
                }
            }
            NodeBody::Leaf(value) => {
                let cloned_hash = self.cached_hash.get().copied();
                Self {
                    node_type: self.node_type,
                    dirty: self.dirty,
                    reference: self.reference,
                    cached_hash: clone_cached_hash(cloned_hash),
                    body: NodeBody::Leaf(value.clone()),
                }
            }
        }
    }
}

impl Node {
    /// Creates an empty node.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            node_type: NodeType::Empty,
            dirty: false,
            reference: 0,
            cached_hash: OnceLock::new(),
            body: NodeBody::Empty,
        }
    }

    /// Returns an `Arc<Node>` wrapping a fresh empty node.
    #[inline]
    #[must_use]
    pub fn empty_arc() -> Arc<Self> {
        Arc::new(Self::new())
    }

    /// Creates a new branch node with default children.
    #[must_use]
    pub fn new_branch() -> Self {
        Self {
            node_type: NodeType::BranchNode,
            dirty: true,
            reference: 1,
            cached_hash: OnceLock::new(),
            body: NodeBody::Branch(Box::new([const { None }; BRANCH_CHILD_COUNT])),
        }
    }

    /// Creates a new extension node with the given path and child.
    pub fn new_extension(key: Vec<u8>, next: Self) -> MptResult<Self> {
        Self::new_extension_inline(ExtensionKey::from_vec(key), next)
    }

    /// Creates a new extension node from a borrowed nibble slice (zero heap allocation
    /// when `key.len() <= 16`).
    #[inline]
    pub fn new_extension_from_slice(key: &[u8], next: Self) -> MptResult<Self> {
        Self::new_extension_inline(ExtensionKey::from_slice(key), next)
    }

    /// Creates a new extension node wrapping an existing child `Arc<Node>` without cloning.
    #[inline]
    pub(super) fn new_extension_with_arc(key: &[u8], next: Arc<Self>) -> MptResult<Self> {
        if key.is_empty() {
            return Err(MptError::invalid("extension node requires non-empty key"));
        }
        Ok(Self {
            node_type: NodeType::ExtensionNode,
            dirty: true,
            reference: 1,
            cached_hash: OnceLock::new(),
            body: NodeBody::Extension {
                key: ExtensionKey::from_slice(key),
                next: Some(next),
            },
        })
    }

    #[inline]
    pub(super) fn new_extension_inline(key: ExtensionKey, next: Self) -> MptResult<Self> {
        if key.is_empty() {
            return Err(MptError::invalid("extension node requires non-empty key"));
        }

        let next_arc = if next.is_empty() {
            Arc::new(Self::new())
        } else {
            Arc::new(next)
        };
        Ok(Self {
            node_type: NodeType::ExtensionNode,
            dirty: true,
            reference: 1,
            cached_hash: OnceLock::new(),
            body: NodeBody::Extension {
                key,
                next: Some(next_arc),
            },
        })
    }

    /// Creates a new leaf node with the supplied value.
    #[must_use]
    pub const fn new_leaf(value: Vec<u8>) -> Self {
        Self {
            node_type: NodeType::LeafNode,
            dirty: true,
            reference: 1,
            cached_hash: OnceLock::new(),
            body: NodeBody::Leaf(value),
        }
    }

    /// Creates a new hash-only node.
    #[must_use]
    pub const fn new_hash(hash: UInt256) -> Self {
        Self {
            node_type: NodeType::HashNode,
            dirty: false,
            reference: 0,
            cached_hash: OnceLock::new(),
            body: NodeBody::Hash(hash),
        }
    }

    /// Returns the branch children slice, or `&[]` for non-branch nodes.
    #[inline]
    #[must_use]
    pub fn children(&self) -> &[Option<Arc<Self>>] {
        match &self.body {
            NodeBody::Branch(children) => children.as_slice(),
            _ => &[],
        }
    }

    /// Returns a specific branch child handle when present and non-empty.
    #[inline]
    #[must_use]
    pub fn child(&self, index: usize) -> Option<&Arc<Self>> {
        match &self.body {
            NodeBody::Branch(children) => children.get(index).and_then(Option::as_ref),
            _ => None,
        }
    }

    /// Returns a mutable fixed-size array of branch children for branch nodes.
    #[inline]
    pub fn children_mut(&mut self) -> Option<&mut [Option<Arc<Self>>; BRANCH_CHILD_COUNT]> {
        match &mut self.body {
            NodeBody::Branch(children) => Some(children),
            _ => None,
        }
    }

    /// Returns the extension key slice, or `&[]` for non-extension nodes.
    #[inline]
    #[must_use]
    pub fn key(&self) -> &[u8] {
        match &self.body {
            NodeBody::Extension { key, .. } => key.as_slice(),
            _ => &[],
        }
    }

    /// Appends `suffix` to an extension node's nibble key in place.
    #[inline]
    pub(super) fn extend_key(&mut self, suffix: &[u8]) {
        if let NodeBody::Extension { key, .. } = &mut self.body {
            key.extend_from_slice(suffix);
        }
    }

    /// Prepends a single nibble byte to an extension node's key in place.
    #[inline]
    pub(super) fn prepend_key_byte(&mut self, byte: u8) {
        if let NodeBody::Extension { key, .. } = &mut self.body {
            key.insert(0, byte);
        }
    }

    /// Sets the extension key on an extension node.
    #[inline]
    pub fn set_key(&mut self, new_key: Vec<u8>) {
        if let NodeBody::Extension { key, .. } = &mut self.body {
            *key = ExtensionKey::from_vec(new_key);
        }
    }

    /// Takes the inline extension key out of an extension node, leaving it empty.
    #[inline]
    pub(super) fn take_key_inline(&mut self) -> ExtensionKey {
        match &mut self.body {
            NodeBody::Extension { key, .. } => std::mem::take(key),
            _ => ExtensionKey::new(),
        }
    }

    /// Takes the extension key out of an extension node, leaving an empty key.
    #[inline]
    pub fn take_key(&mut self) -> Vec<u8> {
        self.take_key_inline().into_vec()
    }

    /// Returns the next node handle for an extension node, if present.
    #[inline]
    #[must_use]
    pub fn next(&self) -> Option<&Arc<Self>> {
        match &self.body {
            NodeBody::Extension { next, .. } => next.as_ref(),
            _ => None,
        }
    }

    /// Replaces the next node handle on an extension node.
    #[inline]
    pub fn set_next_arc(&mut self, new_next: Option<Arc<Self>>) {
        if let NodeBody::Extension { next, .. } = &mut self.body {
            *next = new_next;
        }
    }

    /// Takes the next node `Arc` out of an extension node without unwrapping it.
    #[inline]
    pub fn take_next_arc(&mut self) -> Option<Arc<Self>> {
        match &mut self.body {
            NodeBody::Extension { next, .. } => next.take(),
            _ => None,
        }
    }

    /// Returns the stored value slice for a leaf node, or `&[]` for other node types.
    #[inline]
    #[must_use]
    pub fn value(&self) -> &[u8] {
        match &self.body {
            NodeBody::Leaf(value) => value.as_slice(),
            _ => &[],
        }
    }

    /// Replaces the stored value on a leaf node.
    #[inline]
    pub fn set_value(&mut self, new_value: Vec<u8>) {
        if let NodeBody::Leaf(value) = &mut self.body {
            *value = new_value;
        }
    }

    /// Overwrites a leaf node's stored value from a borrowed slice in place,
    /// reusing its existing buffer capacity and marking the node dirty.
    #[inline]
    pub(super) fn overwrite_leaf_value_in_place(&mut self, new_value: &[u8]) {
        if let NodeBody::Leaf(value) = &mut self.body {
            value.clear();
            value.extend_from_slice(new_value);
            self.reference = 1;
            self.set_dirty();
        }
    }

    /// Replaces a leaf node's stored value with an owned buffer without copying.
    #[inline]
    pub(super) fn overwrite_leaf_value_owned(&mut self, new_value: Vec<u8>) {
        if let NodeBody::Leaf(value) = &mut self.body {
            *value = new_value;
            self.reference = 1;
            self.set_dirty();
        }
    }

    /// Consumes a leaf node and returns its owned value bytes.
    #[inline]
    #[must_use]
    pub fn take_value(self) -> Vec<u8> {
        match self.body {
            NodeBody::Leaf(value) => value,
            _ => Vec::new(),
        }
    }

    /// Returns `true` if the node represents the empty sentinel.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.node_type == NodeType::Empty
    }

    /// Returns `true` if this node has not yet been flushed into `MptCache`.
    #[inline]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Clears the uncommitted dirty flag once the node has been registered in `MptCache`.
    #[inline]
    pub fn clear_dirty(&mut self) {
        self.dirty = false;
    }

    /// Gets a mutable reference to a child node, cloning from Arc or initializing an empty node if necessary.
    ///
    /// This implements copy-on-write semantics for efficient updates.
    pub fn get_child_mut(&mut self, index: usize) -> Option<&mut Self> {
        match &mut self.body {
            NodeBody::Branch(children) if index < children.len() => Some(Arc::make_mut(
                children[index].get_or_insert_with(|| Arc::new(Self::new())),
            )),
            _ => None,
        }
    }

    /// Gets a mutable reference to the next node, cloning from Arc if necessary.
    ///
    /// This implements copy-on-write semantics for efficient updates.
    pub fn get_next_mut(&mut self) -> Option<&mut Self> {
        match &mut self.body {
            NodeBody::Extension { next, .. } => next.as_mut().map(Arc::make_mut),
            _ => None,
        }
    }

    /// Sets a child node at the given index.
    pub fn set_child(&mut self, index: usize, child: Self) {
        if let NodeBody::Branch(children) = &mut self.body
            && index < children.len()
        {
            children[index] = if child.is_empty() {
                None
            } else {
                Some(Arc::new(child))
            };
            self.set_dirty();
        }
    }

    /// Sets a child node handle at the given index.
    pub fn set_child_arc(&mut self, index: usize, child: Arc<Self>) {
        if let NodeBody::Branch(children) = &mut self.body
            && index < children.len()
        {
            children[index] = if child.is_empty() { None } else { Some(child) };
            self.set_dirty();
        }
    }

    /// Clears a branch child slot back to empty (`None`) and marks the node dirty.
    #[inline]
    pub(crate) fn clear_child(&mut self, index: usize) {
        if let NodeBody::Branch(children) = &mut self.body
            && index < children.len()
        {
            children[index] = None;
            self.set_dirty();
        }
    }

    /// Lock-free `&mut self` setter for cached node hash.
    #[inline]
    pub(crate) fn set_cached_hash_mut(&mut self, hash: UInt256) {
        if !matches!(self.body, NodeBody::Hash(_)) {
            let _ = self.cached_hash.take();
            let _ = self.cached_hash.set(hash);
        }
    }

    /// Lock-free `&mut self` getter for cached node hash.
    #[inline]
    pub(crate) fn cached_hash_mut(&mut self) -> Option<UInt256> {
        match self.body {
            NodeBody::Hash(hash) => Some(hash),
            _ => self.cached_hash.get_mut().map(|hash| *hash),
        }
    }

    /// Takes the next node from an extension node.
    pub fn take_next(&mut self) -> Option<Self> {
        self.take_next_arc().map(|arc| match Arc::try_unwrap(arc) {
            Ok(node) => node,
            Err(arc) => (*arc).clone(),
        })
    }
}
