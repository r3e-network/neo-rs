mod codec;
mod hash;
#[cfg(test)]
mod tests;

use super::error::{MptError, MptResult};
use super::node_type::NodeType;
use neo_primitives::UInt256;
use parking_lot::RwLock;
use std::mem;
use std::sync::{Arc, LazyLock};

static EMPTY_NODE_ARC: LazyLock<Arc<Node>> = LazyLock::new(|| Arc::new(Node::new()));

const MAX_STORAGE_KEY_SIZE: usize = 64;
/// Maximum MPT leaf value byte length matching C# `Neo.Cryptography.MPTTrie.Node.MaxValueLength`
/// (`byte.MaxValue * 514 + 5`, i.e. `131_070 + 5` bytes).
const MAX_STORAGE_VALUE_SIZE: usize = u8::MAX as usize * 514 + 5;

/// Total number of children supported by a branch node (16 nibbles + value).
pub const BRANCH_CHILD_COUNT: usize = 17;
/// Index used by branch nodes to store their value.
pub const BRANCH_VALUE_INDEX: usize = BRANCH_CHILD_COUNT - 1;
/// Maximum key length when expressed as nibbles (matches C# `ApplicationEngine` constraints).
pub const MAX_KEY_LENGTH: usize = (MAX_STORAGE_KEY_SIZE + mem::size_of::<i32>()) * 2;
/// Maximum value length supported by the trie (`MaxStorageValueSize + sizeof(bool)` = `131_076`,
/// matching C# `Trie.MaxValueLength`).
pub const MAX_VALUE_LENGTH: usize = MAX_STORAGE_VALUE_SIZE + mem::size_of::<bool>();
/// Maximum deserialization recursion depth (key nibble count plus bounded headroom).
pub const MAX_NODE_DESERIALIZE_DEPTH: usize = MAX_KEY_LENGTH + 16;

#[derive(Debug)]
pub(super) enum NodeBody {
    Empty,
    Hash(UInt256),
    Leaf(Vec<u8>),
    Extension {
        key: Vec<u8>,
        next: Option<Arc<Node>>,
    },
    Branch(Box<[Arc<Node>; BRANCH_CHILD_COUNT]>),
}

#[derive(Debug, Default, Clone)]
pub(super) struct NodeHashCache {
    pub(super) hash: Option<UInt256>,
    pub(super) preimage: Option<Vec<u8>>,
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
    /// Combined cached node hash and serialized preimage (without reference suffix).
    /// Boxed to keep `Node` compact in memory when hashes are unpopulated (e.g. `Hash`/`Empty` nodes).
    pub(super) hash_cache: RwLock<Option<Box<NodeHashCache>>>,
    /// Variant-specific payload.
    pub(super) body: NodeBody,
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
                hash_cache: RwLock::new(None),
                body: NodeBody::Hash(*hash),
            },
            NodeBody::Branch(children) => {
                let cloned_cache = self.hash_cache.read().as_ref().and_then(|cache| {
                    cache.hash.map(|hash| {
                        Box::new(NodeHashCache {
                            hash: Some(hash),
                            preimage: None,
                        })
                    })
                });
                Self {
                    node_type: self.node_type,
                    dirty: self.dirty,
                    reference: self.reference,
                    hash_cache: RwLock::new(cloned_cache),
                    body: NodeBody::Branch(Box::new(std::array::from_fn(|i| {
                        Arc::clone(&children[i])
                    }))),
                }
            }
            NodeBody::Extension { key, next } => {
                let cloned_cache = self.hash_cache.read().as_ref().and_then(|cache| {
                    cache.hash.map(|hash| {
                        Box::new(NodeHashCache {
                            hash: Some(hash),
                            preimage: None,
                        })
                    })
                });
                Self {
                    node_type: self.node_type,
                    dirty: self.dirty,
                    reference: self.reference,
                    hash_cache: RwLock::new(cloned_cache),
                    body: NodeBody::Extension {
                        key: key.clone(),
                        next: next.as_ref().map(Arc::clone),
                    },
                }
            }
            NodeBody::Leaf(value) => {
                let cloned_cache = self.hash_cache.read().as_ref().and_then(|cache| {
                    cache.hash.map(|hash| {
                        Box::new(NodeHashCache {
                            hash: Some(hash),
                            preimage: None,
                        })
                    })
                });
                Self {
                    node_type: self.node_type,
                    dirty: self.dirty,
                    reference: self.reference,
                    hash_cache: RwLock::new(cloned_cache),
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
            hash_cache: RwLock::new(None),
            body: NodeBody::Empty,
        }
    }

    /// Returns a shared `Arc<Node>` pointing to the immutable empty node sentinel.
    #[inline]
    #[must_use]
    pub fn empty_arc() -> Arc<Self> {
        Arc::clone(&EMPTY_NODE_ARC)
    }

    /// Creates a new branch node with default children.
    #[must_use]
    pub fn new_branch() -> Self {
        Self {
            node_type: NodeType::BranchNode,
            dirty: true,
            reference: 1,
            hash_cache: RwLock::new(None),
            body: NodeBody::Branch(Box::new(std::array::from_fn(|_| Self::empty_arc()))),
        }
    }

    /// Creates a new extension node with the given path and child.
    pub fn new_extension(key: Vec<u8>, next: Self) -> MptResult<Self> {
        if key.is_empty() {
            return Err(MptError::invalid("extension node requires non-empty key"));
        }

        let next_arc = if next.is_empty() {
            Self::empty_arc()
        } else {
            Arc::new(next)
        };
        Ok(Self {
            node_type: NodeType::ExtensionNode,
            dirty: true,
            reference: 1,
            hash_cache: RwLock::new(None),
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
            hash_cache: RwLock::new(None),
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
            hash_cache: RwLock::new(None),
            body: NodeBody::Hash(hash),
        }
    }

    /// Returns the branch children slice, or `&[]` for non-branch nodes.
    #[inline]
    #[must_use]
    pub fn children(&self) -> &[Arc<Self>] {
        match &self.body {
            NodeBody::Branch(children) => children.as_slice(),
            _ => &[],
        }
    }

    /// Returns a mutable fixed-size array of branch children for branch nodes.
    #[inline]
    pub fn children_mut(&mut self) -> Option<&mut [Arc<Self>; BRANCH_CHILD_COUNT]> {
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

    /// Returns a mutable reference to the extension key for extension nodes.
    #[inline]
    pub fn key_mut(&mut self) -> Option<&mut Vec<u8>> {
        match &mut self.body {
            NodeBody::Extension { key, .. } => Some(key),
            _ => None,
        }
    }

    /// Sets the extension key on an extension node.
    #[inline]
    pub fn set_key(&mut self, new_key: Vec<u8>) {
        if let NodeBody::Extension { key, .. } = &mut self.body {
            *key = new_key;
        }
    }

    /// Takes the extension key out of an extension node, leaving an empty `Vec`.
    #[inline]
    pub fn take_key(&mut self) -> Vec<u8> {
        match &mut self.body {
            NodeBody::Extension { key, .. } => std::mem::take(key),
            _ => Vec::new(),
        }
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

    /// Gets a mutable reference to a child node, cloning from Arc if necessary.
    ///
    /// This implements copy-on-write semantics for efficient updates.
    pub fn get_child_mut(&mut self, index: usize) -> Option<&mut Self> {
        match &mut self.body {
            NodeBody::Branch(children) if index < children.len() => {
                Some(Arc::make_mut(&mut children[index]))
            }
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
        let child_arc = if child.is_empty() {
            Self::empty_arc()
        } else {
            Arc::new(child)
        };
        self.set_child_arc(index, child_arc);
    }

    /// Sets a child node handle at the given index.
    pub fn set_child_arc(&mut self, index: usize, child: Arc<Self>) {
        if let NodeBody::Branch(children) = &mut self.body
            && index < children.len()
        {
            children[index] = if child.is_empty() {
                Self::empty_arc()
            } else {
                child
            };
            self.set_dirty();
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
