//! MPT Node Type enumeration matching C# Neo.Cryptography.MPTTrie.NodeType

use serde::{Deserialize, Serialize};

/// Node types in the Merkle Patricia Trie
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum NodeType {
    /// Branch node with up to 17 children
    BranchNode = 0x00,
    /// Extension node with a key prefix and single child
    ExtensionNode = 0x01,
    /// Leaf node containing a value
    LeafNode = 0x02,
    /// Hash-only node representing a not-yet-loaded child.
    HashNode = 0x03,
    /// Empty node
    Empty = 0x04,
}

impl NodeType {
    /// Convert from byte representation without heap-allocating an error message.
    #[must_use]
    pub const fn from_byte_checked(b: u8) -> Option<Self> {
        match b {
            0x00 => Some(Self::BranchNode),
            0x01 => Some(Self::ExtensionNode),
            0x02 => Some(Self::LeafNode),
            0x03 => Some(Self::HashNode),
            0x04 => Some(Self::Empty),
            _ => None,
        }
    }

    /// Convert from byte representation
    pub fn from_byte(b: u8) -> Result<Self, String> {
        Self::from_byte_checked(b).ok_or_else(|| format!("Invalid NodeType byte: {b}"))
    }

    /// Convert to byte representation
    #[must_use]
    pub const fn to_byte(self) -> u8 {
        self as u8
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_node_type_roundtrip_and_invalid_rejected() {
        let b: u8 = kani::any();
        match NodeType::from_byte_checked(b) {
            Some(nt) => {
                assert!(b <= 0x04);
                assert!(nt.to_byte() == b);
            }
            None => {
                assert!(b > 0x04);
            }
        }
    }
}
