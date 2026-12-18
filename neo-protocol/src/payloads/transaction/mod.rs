// Copyright (C) 2015-2025 The Neo Project.
// Licensed under the MIT License. See LICENSE file for details.

use super::{Signer, TransactionAttribute, Witness};
use neo_primitives::UInt256;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

/// Maximum transaction size.
pub const MAX_TRANSACTION_SIZE: usize = 102400;
/// Maximum combined signer and attribute count on deserialization.
pub const MAX_TRANSACTION_ATTRIBUTES: usize = 16;
/// Version, nonce, system fee, network fee, and valid-until height widths.
pub const HEADER_SIZE: usize = 1 + 4 + 8 + 8 + 4;

/// Shared immutable payload backing one or more `Transaction` handles.
///
/// Every field except the lazily-computed `_size` cache is logically shared
/// between clones, so block conversions and receipt projection can clone a
/// transaction with a single reference-count bump instead of duplicating its
/// signer, attribute, script, and witness buffers. Any mutation goes through
/// `Arc::make_mut`, which restores the historical deep-copy behaviour.
#[derive(Debug)]
pub(super) struct TransactionInner {
    pub(super) version: u8,
    pub(super) nonce: u32,
    pub(super) system_fee: i64,
    pub(super) network_fee: i64,
    pub(super) valid_until_block: u32,
    pub(super) signers: Vec<Signer>,
    pub(super) attributes: Vec<TransactionAttribute>,
    pub(super) script: Vec<u8>,
    pub(super) witnesses: Vec<Witness>,
    pub(super) _hash: OnceLock<UInt256>,
    /// Cached serialized wire byte count (`0` means unset; valid Neo transactions are always `>= HEADER_SIZE`).
    pub(super) _wire_size: AtomicUsize,
}

impl TransactionInner {
    #[inline]
    pub(super) fn invalidate_hash(&mut self) {
        self._hash = OnceLock::new();
    }
}

impl Clone for TransactionInner {
    fn clone(&self) -> Self {
        let _hash = OnceLock::new();
        if let Some(&h) = self._hash.get() {
            let _ = _hash.set(h);
        }
        Self {
            version: self.version,
            nonce: self.nonce,
            system_fee: self.system_fee,
            network_fee: self.network_fee,
            valid_until_block: self.valid_until_block,
            signers: self.signers.clone(),
            attributes: self.attributes.clone(),
            script: self.script.clone(),
            witnesses: self.witnesses.clone(),
            _hash,
            _wire_size: AtomicUsize::new(self._wire_size.load(Ordering::Relaxed)),
        }
    }
}

/// Normative transaction data, without VM projection or snapshot verification.
pub struct Transaction {
    pub(super) inner: Arc<TransactionInner>,
    /// Cached serialized size (`0` means unset).
    pub(super) _size: AtomicUsize,
}
impl Clone for Transaction {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            _size: AtomicUsize::new(0),
        }
    }
}
impl fmt::Debug for Transaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transaction")
            .field("version", &self.inner.version)
            .field("nonce", &self.inner.nonce)
            .field("system_fee", &self.inner.system_fee)
            .field("network_fee", &self.inner.network_fee)
            .field("valid_until_block", &self.inner.valid_until_block)
            .field("signers", &self.inner.signers)
            .field("attributes", &self.inner.attributes)
            .field("script", &self.inner.script)
            .field("witnesses", &self.inner.witnesses)
            .field("_hash", &self.inner._hash)
            .field("_size", &self._size)
            .field("_wire_size", &self.inner._wire_size)
            .finish()
    }
}
impl Serialize for Transaction {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("Transaction", 9)?;
        state.serialize_field("version", &self.inner.version)?;
        state.serialize_field("nonce", &self.inner.nonce)?;
        state.serialize_field("system_fee", &self.inner.system_fee)?;
        state.serialize_field("network_fee", &self.inner.network_fee)?;
        state.serialize_field("valid_until_block", &self.inner.valid_until_block)?;
        state.serialize_field("signers", &self.inner.signers)?;
        state.serialize_field("attributes", &self.inner.attributes)?;
        state.serialize_field("script", &self.inner.script)?;
        state.serialize_field("witnesses", &self.inner.witnesses)?;
        state.end()
    }
}
#[derive(Deserialize)]
#[serde(rename = "Transaction")]
struct TransactionData {
    version: u8,
    nonce: u32,
    system_fee: i64,
    network_fee: i64,
    valid_until_block: u32,
    signers: Vec<Signer>,
    attributes: Vec<TransactionAttribute>,
    script: Vec<u8>,
    witnesses: Vec<Witness>,
}
impl<'de> Deserialize<'de> for Transaction {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let data = TransactionData::deserialize(deserializer)?;
        Ok(Self {
            inner: Arc::new(TransactionInner {
                version: data.version,
                nonce: data.nonce,
                system_fee: data.system_fee,
                network_fee: data.network_fee,
                valid_until_block: data.valid_until_block,
                signers: data.signers,
                attributes: data.attributes,
                script: data.script,
                witnesses: data.witnesses,
                _hash: OnceLock::new(),
                _wire_size: AtomicUsize::new(0),
            }),
            _size: AtomicUsize::new(0),
        })
    }
}
mod core;
mod json;
mod serialization;
mod traits;
