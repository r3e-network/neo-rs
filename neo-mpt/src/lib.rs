//! Merkle Patricia Trie implementation ported from the C# Neo node.
//!
//! This module mirrors `Neo.Cryptography.MPTTrie` providing the `Node`, `MptCache`
//! and `Trie` types together with the supporting serialization logic used
//! throughout the Neo stack.

#![deny(unsafe_code)]

/// Single-pass O(N) bottom-up canonical MPT builder (Staged Sync / Snap Sync)
pub mod bottom_up;
/// Cache management for MPT nodes
pub mod cache;
/// Error types for MPT operations
pub mod error;
/// MPT node types and operations
pub mod node;
/// Node type enumeration
pub mod node_type;
/// Path-addressed (pruned) MPT trie implementation
pub mod path_trie;
/// Optional MPT wall-clock profiling
pub mod profile;
/// Opt-in cache for repeated MPT proof construction
pub mod proof_cache;
/// StateService wire format of state proofs (`getproof` / `verifyproof`)
pub mod proof_wire;
/// Zero-`Node` raw-byte MPT lookup and wire-encoded proof extraction
pub mod raw_proof;
/// MPT trie implementation
pub mod trie;

#[cfg(test)]
mod tests;

pub use bottom_up::{BottomUpBuildStats, build_hash_trie_bottom_up, build_path_trie_bottom_up};
pub use cache::get_cache_count;
pub use cache::get_cache_stats;
pub use cache::{
    GlobalNodeCache, MemorySnapshot, MptCache, MptEncodedNodes, MptEncodedPathNodes, MptScratch,
    MptStoreSnapshot, NODE_KEY_PREFIX, node_key,
};
/// Type alias for [`MptCache`].
pub type Cache<S> = MptCache<S>;
pub use error::{MptError, MptResult};
pub use node::{MAX_KEY_LENGTH, MAX_VALUE_LENGTH, Node};
pub use node_type::NodeType;
pub use path_trie::{PATH_NODE_KEY_PREFIX, PATH_VALUE_SLOT_SENTINEL, PathTrie, path_node_key};
pub use profile::{MptProfile, MptProfileSnapshot, MptProfileStage};
pub use proof_cache::{
    CommittedRoot, PROOF_FORMAT_VERSION, ProofBundle, ProofCache, ProofCacheConfig, ProofCacheKey,
    ProofCacheNamespace, ProofCacheStats,
};
pub use proof_wire::{
    BorrowedStateProof, MAX_PROOF_KEY_BYTES, MAX_PROOF_NODE_BYTES, MAX_PROOF_NODES, StateProof,
};
pub use trie::{Trie, TrieEntry, verify_proof};
