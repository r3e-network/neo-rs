// Copyright (C) 2015-2025 The Neo Project.
// Licensed under the MIT License. See LICENSE file for details.
use super::{codec_hash, single_witness_script};
use crate::witness::{Witness, WitnessData};
use neo_primitives::PrimitiveResult;
use neo_primitives::codec::IoResult;
use neo_primitives::{UInt160, UInt256};
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;
mod serialization;

/// A payload block header with exactly one witness.
#[derive(Debug, Serialize, Deserialize)]
pub struct Header {
    version: u32,
    prev_hash: UInt256,
    merkle_root: UInt256,
    timestamp: u64,
    nonce: u64,
    index: u32,
    primary_index: u8,
    next_consensus: UInt160,
    /// The header witness.
    pub witness: Witness,
    #[serde(skip)]
    _hash: OnceLock<UInt256>,
}
impl Clone for Header {
    fn clone(&self) -> Self {
        let cached = OnceLock::new();
        if let Some(hash) = self._hash.get().copied() {
            let _ = cached.set(hash);
        }
        Self {
            version: self.version,
            prev_hash: self.prev_hash,
            merkle_root: self.merkle_root,
            timestamp: self.timestamp,
            nonce: self.nonce,
            index: self.index,
            primary_index: self.primary_index,
            next_consensus: self.next_consensus,
            witness: self.witness.clone(),
            _hash: cached,
        }
    }
}
impl PartialEq for Header {
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version
            && self.prev_hash == other.prev_hash
            && self.merkle_root == other.merkle_root
            && self.timestamp == other.timestamp
            && self.nonce == other.nonce
            && self.index == other.index
            && self.primary_index == other.primary_index
            && self.next_consensus == other.next_consensus
            && self.witness == other.witness
    }
}
impl Eq for Header {}
impl Header {
    /// Fixed serialized width of the unsigned header prefix.
    pub const UNSIGNED_WIRE_SIZE: usize = crate::header_wire::UnsignedHeader::WIRE_SIZE;

    /// Creates a header from explicit field values and an optional precomputed hash.
    #[allow(clippy::too_many_arguments)]
    pub fn from_parts(
        version: u32,
        prev_hash: UInt256,
        merkle_root: UInt256,
        timestamp: u64,
        nonce: u64,
        index: u32,
        primary_index: u8,
        next_consensus: UInt160,
        witness: Witness,
        cached_hash: Option<UInt256>,
    ) -> Self {
        let cache = OnceLock::new();
        if let Some(hash) = cached_hash {
            let _ = cache.set(hash);
        }
        Self {
            version,
            prev_hash,
            merkle_root,
            timestamp,
            nonce,
            index,
            primary_index,
            next_consensus,
            witness,
            _hash: cache,
        }
    }

    /// Returns the unsigned 109-byte header projection (block-hash preimage fields).
    #[inline]
    pub fn to_unsigned(&self) -> crate::header_wire::UnsignedHeader {
        self.unsigned()
    }

    /// Constructs a [`Header`] from an [`UnsignedHeader`](crate::header_wire::UnsignedHeader),
    /// a witness, and an optional precomputed single-SHA256 hash.
    #[inline]
    pub fn from_unsigned(
        unsigned: crate::header_wire::UnsignedHeader,
        witness: Witness,
        cached_hash: Option<UInt256>,
    ) -> Self {
        Self::from_parts(
            unsigned.version,
            unsigned.previous_hash,
            unsigned.merkle_root,
            unsigned.timestamp,
            unsigned.nonce,
            unsigned.index,
            unsigned.primary_index,
            unsigned.next_consensus,
            witness,
            cached_hash,
        )
    }

    /// Creates a default header.
    pub fn new() -> Self {
        Self {
            version: 0,
            prev_hash: UInt256::default(),
            merkle_root: UInt256::default(),
            timestamp: 0,
            nonce: 0,
            index: 0,
            primary_index: 0,
            next_consensus: UInt160::default(),
            witness: Witness::new(),
            _hash: OnceLock::new(),
        }
    }
    /// Gets the format version.
    pub fn version(&self) -> u32 {
        self.version
    }
    /// Sets the version and invalidates the hash.
    pub fn set_version(&mut self, value: u32) {
        self.version = value;
        self._hash = OnceLock::new();
    }
    /// Gets the previous block hash.
    pub fn prev_hash(&self) -> &UInt256 {
        &self.prev_hash
    }
    /// Sets the previous hash and invalidates the hash.
    pub fn set_prev_hash(&mut self, value: UInt256) {
        self.prev_hash = value;
        self._hash = OnceLock::new();
    }
    /// Gets the transaction merkle root.
    pub fn merkle_root(&self) -> &UInt256 {
        &self.merkle_root
    }
    /// Sets the merkle root and invalidates the hash.
    pub fn set_merkle_root(&mut self, value: UInt256) {
        self.merkle_root = value;
        self._hash = OnceLock::new();
    }
    /// Gets the millisecond timestamp.
    pub fn timestamp(&self) -> u64 {
        self.timestamp
    }
    /// Sets the timestamp and invalidates the hash.
    pub fn set_timestamp(&mut self, value: u64) {
        self.timestamp = value;
        self._hash = OnceLock::new();
    }
    /// Gets the consensus nonce.
    pub fn nonce(&self) -> u64 {
        self.nonce
    }
    /// Sets the nonce and invalidates the hash.
    pub fn set_nonce(&mut self, value: u64) {
        self.nonce = value;
        self._hash = OnceLock::new();
    }
    /// Gets the height.
    pub fn index(&self) -> u32 {
        self.index
    }
    /// Sets the height and invalidates the hash.
    pub fn set_index(&mut self, value: u32) {
        self.index = value;
        self._hash = OnceLock::new();
    }
    /// Gets the primary consensus node index.
    pub fn primary_index(&self) -> u8 {
        self.primary_index
    }
    /// Sets the primary index and invalidates the hash.
    pub fn set_primary_index(&mut self, value: u8) {
        self.primary_index = value;
        self._hash = OnceLock::new();
    }
    /// Gets the next consensus address.
    pub fn next_consensus(&self) -> &UInt160 {
        &self.next_consensus
    }
    /// Sets the next consensus address and invalidates the hash.
    pub fn set_next_consensus(&mut self, value: UInt160) {
        self.next_consensus = value;
        self._hash = OnceLock::new();
    }
    /// Gets the hash, failing closed on unsigned encoding failure.
    pub fn hash(&self) -> UInt256 {
        match self.try_hash() {
            Ok(hash) => hash,
            Err(err) => panic!("Header unsigned serialization failed: {err}"),
        }
    }
    /// Gets the cached single-SHA256 hash without locking on warm reads.
    pub fn try_hash(&self) -> IoResult<UInt256> {
        Ok(*self._hash.get_or_init(|| self.unsigned().hash()))
    }
    /// Computes or returns the cached single-SHA256 hash without cloning the header.
    pub fn computed_hash(&self) -> IoResult<UInt256> {
        self.try_hash()
    }
}
impl Default for Header {
    fn default() -> Self {
        Self::new()
    }
}
impl neo_primitives::Verifiable for Header {
    fn verify(&self) -> bool {
        true
    }
    fn hash(&self) -> PrimitiveResult<UInt256> {
        codec_hash(self.computed_hash())
    }
    fn hash_data(&self) -> Vec<u8> {
        Header::hash_data(self)
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
impl WitnessData for Header {
    fn witnesses(&self) -> Vec<&Witness> {
        vec![&self.witness]
    }
    fn witnesses_mut(&mut self) -> Vec<&mut Witness> {
        vec![&mut self.witness]
    }
}
impl neo_primitives::SerializablePayload for Header {
    fn hash_data(&self) -> Vec<u8> {
        Header::hash_data(self)
    }
    fn witness_count(&self) -> usize {
        1
    }
    fn invocation_script(&self, index: usize) -> &[u8] {
        single_witness_script(&self.witness, index, Witness::invocation_script)
    }
    fn verification_script(&self, index: usize) -> &[u8] {
        single_witness_script(&self.witness, index, Witness::verification_script)
    }
}
