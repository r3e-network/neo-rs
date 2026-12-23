//! Storage key builders shared by the ledger contract and callers.
//!
//! Migrated from `neo-core/src/smart_contract/native/ledger_contract/keys.rs`.
//!
//! Import adaptation:
//! - `crate::smart_contract::StorageKey` → `neo_storage::StorageKey`
//! - `crate::{UInt160, UInt256}` → `neo_primitives::{UInt160, UInt256}`

use super::{
    PREFIX_BLOCK, PREFIX_BLOCK_HASH, PREFIX_CURRENT_BLOCK, PREFIX_LAST_HEADER_WITH_SCRIPT,
    PREFIX_TRANSACTION,
};
use neo_primitives::{UINT160_SIZE, UINT256_SIZE, UInt160, UInt256};
use neo_storage::StorageKey;

/// Key-building helpers shared across ledger contract call sites.
pub(crate) fn block_hash_storage_key(contract_id: i32, index: u32) -> StorageKey {
    // C# StorageKey.Create(id, prefix, uint) writes the index big-endian so
    // that key order matches numeric order; keep byte-for-byte parity.
    let mut key = [0u8; 1 + std::mem::size_of::<u32>()];
    key[0] = PREFIX_BLOCK_HASH;
    key[1..].copy_from_slice(&index.to_be_bytes());
    StorageKey::from_slice(contract_id, &key)
}

pub(crate) fn block_storage_key(contract_id: i32, hash: &UInt256) -> StorageKey {
    StorageKey::from_prefix_and_suffix(contract_id, PREFIX_BLOCK, hash.as_ref())
}

#[inline]
pub(crate) fn raw_block_hash_key(contract_id: i32, index: u32) -> Vec<u8> {
    let mut raw = Vec::with_capacity(std::mem::size_of::<i32>() + 1 + std::mem::size_of::<u32>());
    raw.extend_from_slice(&contract_id.to_le_bytes());
    raw.push(PREFIX_BLOCK_HASH);
    raw.extend_from_slice(&index.to_be_bytes());
    raw
}

#[inline]
pub(crate) fn raw_block_key(contract_id: i32, hash: &UInt256) -> Vec<u8> {
    let mut raw = Vec::with_capacity(std::mem::size_of::<i32>() + 1 + UINT256_SIZE);
    raw.extend_from_slice(&contract_id.to_le_bytes());
    raw.push(PREFIX_BLOCK);
    raw.extend_from_slice(hash.as_ref());
    raw
}

#[inline]
pub(crate) fn raw_current_block_key(contract_id: i32) -> Vec<u8> {
    let mut raw = Vec::with_capacity(std::mem::size_of::<i32>() + 1);
    raw.extend_from_slice(&contract_id.to_le_bytes());
    raw.push(PREFIX_CURRENT_BLOCK);
    raw
}

#[inline]
pub(crate) fn last_header_with_script_storage_key(contract_id: i32) -> StorageKey {
    StorageKey::from_slice(contract_id, &[PREFIX_LAST_HEADER_WITH_SCRIPT])
}

pub(crate) fn transaction_storage_key(contract_id: i32, hash: &UInt256) -> StorageKey {
    StorageKey::from_prefix_and_suffix(contract_id, PREFIX_TRANSACTION, hash.as_ref())
}

#[inline]
pub(crate) fn raw_transaction_key(contract_id: i32, hash: &UInt256) -> Vec<u8> {
    let mut raw = Vec::with_capacity(std::mem::size_of::<i32>() + 1 + UINT256_SIZE);
    raw.extend_from_slice(&contract_id.to_le_bytes());
    raw.push(PREFIX_TRANSACTION);
    raw.extend_from_slice(hash.as_ref());
    raw
}

pub(crate) fn transaction_conflict_storage_key(
    contract_id: i32,
    hash: &UInt256,
    signer: &UInt160,
) -> StorageKey {
    let mut key = [0u8; 1 + UINT256_SIZE + UINT160_SIZE];
    key[0] = PREFIX_TRANSACTION;
    key[1..1 + UINT256_SIZE].copy_from_slice(hash.as_ref());
    key[1 + UINT256_SIZE..].copy_from_slice(&signer.as_bytes());
    StorageKey::from_slice(contract_id, &key)
}

pub(crate) fn current_block_storage_key(contract_id: i32) -> StorageKey {
    StorageKey::from_prefix_and_suffix(contract_id, PREFIX_CURRENT_BLOCK, &[])
}
