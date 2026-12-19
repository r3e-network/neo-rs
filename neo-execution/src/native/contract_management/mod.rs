//! ContractManagement native contract - complete production implementation.
//!
//! This module provides the ContractManagement native contract which manages
//! all deployed smart contracts on the Neo blockchain.
//!
//! Migrated from `neo-core/src/smart_contract/native/contract_management/mod.rs`.
//! Import roots move to their owning crates (`neo_primitives`, `neo_storage`,
//! `neo_execution`, `neo_vm`, `neo_codec`); the sibling native leaves are
//! reached through `super::` (i.e. `crate::native::`).

use super::{NativeContract, NativeMethod, PolicyContract};
use crate::application_engine::ApplicationEngine;
use crate::contract_state::{ContractState, NefFile};
use crate::error::CoreError as Error;
use crate::error::CoreResult as Result;
use crate::error::ToNativeError;
use crate::manifest::ContractManifest;
use crate::native::helpers::{NativeHelpers, encode_bigint, stack_item_from_payload};
use neo_primitives::UInt160;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_storage::StorageKey;
use neo_storage::persistence::{PersistenceDataCache, StoreCache};
use neo_vm::BinarySerializer;
use neo_vm::ExecutionEngineLimits;
use neo_vm::StackItem;
use neo_vm::StackValue;
use num_bigint::BigInt;
use num_traits::ToPrimitive;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;

/// Prefix for minimum deployment fee storage
const PREFIX_MINIMUM_DEPLOYMENT_FEE: u8 = 20;
/// Prefix for next available contract ID storage
const PREFIX_NEXT_AVAILABLE_ID: u8 = 15;
/// Prefix for contract storage
pub const PREFIX_CONTRACT: u8 = 8;
/// Prefix for contract hash by ID storage
const PREFIX_CONTRACT_HASH: u8 = 12;
/// Prefix for contract count
const PREFIX_CONTRACT_COUNT: u8 = 16;

/// Default minimum deployment fee (10 GAS in datoshi)
const DEFAULT_MINIMUM_DEPLOYMENT_FEE: i64 = 1_000_000_000;

/// Contract storage state
#[derive(Debug, Clone, Default)]
pub(super) struct ContractStorage {
    /// All deployed contracts by hash
    pub(super) contracts: HashMap<UInt160, ContractState>,
    /// Contract hashes by ID
    pub(super) contract_ids: HashMap<i32, UInt160>,
    /// Next available contract ID
    pub(super) next_id: i32,
    /// Minimum deployment fee
    pub(super) minimum_deployment_fee: i64,
    /// Total number of contracts
    pub(super) contract_count: u32,
}

/// ContractManagement native contract
#[derive(Debug)]
pub struct ContractManagement {
    pub(super) id: i32,
    pub(super) hash: UInt160,
    pub(super) methods: &'static [NativeMethod],
    pub(super) storage: Arc<RwLock<ContractStorage>>,
}

impl ContractManagement {
    /// Native contract identifier for ContractManagement (-1).
    pub const ID: i32 = -1;

    /// Returns the well-known script hash of the ContractManagement native contract.
    pub fn contract_hash() -> UInt160 {
        super::static_contract_hash!("0xfffdc93764dbaddd97c48f252a53ea4643faa3fd")
    }

    #[inline]
    fn storage_key(prefix: u8, suffix: &[u8]) -> Vec<u8> {
        let mut key = Vec::with_capacity(1 + suffix.len());
        key.push(prefix);
        key.extend_from_slice(suffix);
        key
    }

    /// Builds an inline `StorageKey` for a contract state entry (zero heap allocation).
    #[inline]
    pub(crate) fn contract_key(hash: &UInt160) -> StorageKey {
        StorageKey::create_with_uint160(Self::ID, PREFIX_CONTRACT, hash)
    }

    /// Builds an inline `StorageKey` for a contract-id lookup entry (zero heap allocation).
    #[inline]
    pub fn contract_id_key(id: i32) -> StorageKey {
        StorageKey::create_with_int32(Self::ID, PREFIX_CONTRACT_HASH, id)
    }

    /// Builds the storage key for a contract state entry (prefix + script hash).
    #[inline]
    pub fn contract_storage_key(hash: &UInt160) -> Vec<u8> {
        Self::storage_key(PREFIX_CONTRACT, hash.as_bytes().as_ref())
    }

    #[inline]
    fn contract_id_storage_key(id: i32) -> Vec<u8> {
        let bytes = id.to_be_bytes();
        Self::storage_key(PREFIX_CONTRACT_HASH, bytes.as_ref())
    }

    #[cfg(test)]
    #[inline]
    fn contract_count_key() -> Vec<u8> {
        vec![PREFIX_CONTRACT_COUNT]
    }

    #[cfg(test)]
    #[inline]
    fn next_id_key() -> Vec<u8> {
        vec![PREFIX_NEXT_AVAILABLE_ID]
    }

    #[cfg(test)]
    #[inline]
    fn minimum_deployment_fee_key() -> Vec<u8> {
        vec![PREFIX_MINIMUM_DEPLOYMENT_FEE]
    }

    #[inline]
    fn encode_storage_i32(value: i32) -> Vec<u8> {
        encode_bigint(&BigInt::from(value))
    }

    #[inline]
    fn encode_storage_i64(value: i64) -> Vec<u8> {
        encode_bigint(&BigInt::from(value))
    }

    #[inline]
    fn decode_storage_i32(bytes: &[u8]) -> Option<i32> {
        if bytes.is_empty() {
            return Some(0);
        }
        BigInt::from_signed_bytes_le(bytes).to_i32()
    }

    #[inline]
    fn decode_storage_i64(bytes: &[u8]) -> Option<i64> {
        if bytes.is_empty() {
            return Some(0);
        }
        BigInt::from_signed_bytes_le(bytes).to_i64()
    }

    #[inline]
    fn decode_storage_u32(bytes: &[u8]) -> Option<u32> {
        if bytes.is_empty() {
            return Some(0);
        }
        BigInt::from_signed_bytes_le(bytes).to_u32()
    }

    pub(super) fn serialize_contract_state(contract: &ContractState) -> Result<Vec<u8>> {
        contract
            .serialize_binary_stack_value(&ExecutionEngineLimits::default())
            .map_err(|e| Error::serialization(format!("Failed to serialize contract state: {e}")))
    }

    /// Deserializes stored contract state bytes, preferring the binary serializer
    /// stack-value layout and falling back to the legacy `Serializable` format.
    pub fn deserialize_contract_state(bytes: &[u8]) -> Result<ContractState> {
        if bytes.is_empty() {
            return Err(Error::serialization(
                "Contract state payload is empty".to_string(),
            ));
        }

        if let Ok(value) = BinarySerializer::deserialize_stack_value(bytes) {
            let mut contract = ContractState::default();
            if contract.from_stack_value(value).is_ok() {
                return Ok(contract);
            }
        }

        let mut reader = MemoryReader::new(bytes);
        <ContractState as Serializable>::deserialize(&mut reader)
            .map_err(|e| Error::serialization(format!("Failed to deserialize contract state: {e}")))
    }

    fn invoke_deploy_hook_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        contract_hash: &UInt160,
        data: &[u8],
        is_update: bool,
    ) -> Result<()> {
        let data_item = engine
            .native_any_arg(2)
            .cloned()
            .unwrap_or_else(|| stack_item_from_payload(data));
        let args = vec![data_item, StackItem::from_bool(is_update)];
        // C# awaits CallFromNativeContractAsync before SendNotification, so
        // _initialize and _deploy (and their notifications) finish first.
        NativeHelpers::call_contract_method_with_vm(
            engine,
            vm,
            &self.hash,
            contract_hash,
            "_deploy",
            false,
            args,
        )
    }

    /// Creates a new ContractManagement instance
    pub fn new() -> Self {
        // ContractManagement contract hash: 0xfffdc93764dbaddd97c48f252a53ea4643faa3fd
        let hash = Self::contract_hash();

        let storage = ContractStorage {
            contracts: HashMap::new(),
            contract_ids: HashMap::new(),
            next_id: 1,
            minimum_deployment_fee: DEFAULT_MINIMUM_DEPLOYMENT_FEE,
            contract_count: 0,
        };

        Self {
            id: Self::ID,
            hash,
            methods: super::static_native_methods!(ContractManagement::native_methods()),
            storage: Arc::new(RwLock::new(storage)),
        }
    }
}

// Include implementation files
mod deploy;
mod destroy;
mod metadata;
mod native_impl;
mod query;
pub use self::query::{ContractVerifyMethod, VerifyMethodError};
#[cfg(test)]
mod tests;
mod update;
mod validation;
