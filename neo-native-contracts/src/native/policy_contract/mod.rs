//! Policy contract native implementation.
//!
//! Mirrors the behaviour of `Neo.SmartContract.Native.PolicyContract` from the
//! Neo N3 C# reference node.
//!
//! Migrated from `neo-core/src/smart_contract/native/policy_contract/mod.rs`.
//!
//! Import adaptation:
//! - `crate::UInt160` → `neo_primitives::UInt160`
//! - `crate::error::{CoreError, CoreResult, ToNativeError}` → `neo_smart_contract::error::{...}`
//! - `crate::hardfork::Hardfork` → `neo_protocol::Hardfork`
//! - `crate::neo_config::ADDRESS_SIZE` → `neo_primitives::constants::ADDRESS_SIZE`
//! - `crate::neo_vm::StackItem` → `neo_vm::StackItem`
//! - `crate::persistence::read_only_store::ReadOnlyStoreGeneric` → `neo_storage::persistence::read_only_store::ReadOnlyStoreGeneric`
//! - `crate::protocol_settings::ProtocolSettings` → `neo_protocol::ProtocolSettings`
//! - `crate::smart_contract::StorageItem` → `neo_storage::StorageItem`
//! - `crate::smart_contract::application_engine::ApplicationEngine` → `neo_smart_contract::application_engine::ApplicationEngine`
//! - `crate::smart_contract::binary_serializer::BinarySerializer` → `neo_vm::BinarySerializer`
//! - `crate::smart_contract::find_options::FindOptions` → `neo_primitives::find_options::FindOptions`
//! - `crate::smart_contract::manifest::ContractEventDescriptor` → `neo_smart_contract::manifest::ContractEventDescriptor`
//! - `crate::smart_contract::native::stack_value_numeric::{...}` → `neo_vm::StackValue` conversions plus `super::stack_value_numeric::stack_value_to_u32`
//! - `crate::smart_contract::native::{NativeContract, NativeMethod}` → `super::{...}`
//! - `crate::smart_contract::native::{static_contract_hash, static_native_methods}!` → `super::{...}!`
//! - `crate::smart_contract::storage_key::StorageKey` → `neo_storage::StorageKey`

use super::stack_value_numeric::stack_value_to_u32;
use super::{NativeContract, NativeMethod};
use neo_primitives::TransactionAttributeType;
use neo_primitives::UInt160;
use neo_primitives::constants::ADDRESS_SIZE;
use neo_primitives::find_options::FindOptions;
use neo_protocol::Hardfork;
use neo_protocol::ProtocolSettings;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::error::{CoreError as Error, CoreResult as Result, ToNativeError};
use neo_storage::StorageItem;
use neo_storage::StorageKey;
use neo_storage::persistence::read_only_store::ReadOnlyStoreGeneric;
use neo_vm::BinarySerializer;
use neo_vm::StackItem;
use neo_vm::{ExecutionEngineLimits, StackValue};
use num_bigint::{BigInt, Sign};
use num_traits::{ToPrimitive, Zero};

/// Whitelisted fee contract info.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhitelistedContract {
    /// Contract hash.
    pub contract_hash: UInt160,
    /// Method name.
    pub method: String,
    /// Argument count.
    pub arg_count: u32,
    /// Fixed fee in datoshi.
    pub fixed_fee: i64,
}

impl Default for WhitelistedContract {
    fn default() -> Self {
        Self {
            contract_hash: UInt160::zero(),
            method: String::new(),
            arg_count: 0,
            fixed_fee: 0,
        }
    }
}

impl WhitelistedContract {
    /// Converts to a neo-vm-rs stack value.
    pub fn to_stack_value(&self) -> StackValue {
        StackValue::Struct(vec![
            StackValue::ByteString(self.contract_hash.to_bytes()),
            StackValue::ByteString(self.method.as_bytes().to_vec()),
            StackValue::Integer(i64::from(self.arg_count)),
            StackValue::Integer(self.fixed_fee),
        ])
    }

    /// Updates this whitelisted contract from a neo-vm-rs stack value.
    pub fn from_stack_value(&mut self, stack_value: StackValue) -> Result<()> {
        let StackValue::Struct(items) = stack_value else {
            return Err(Error::invalid_format(
                "WhitelistedContract expects Struct stack value",
            ));
        };

        if items.len() < 4 {
            return Err(Error::invalid_format(format!(
                "WhitelistedContract stack value must contain 4 elements, found {}",
                items.len()
            )));
        }

        if let Some(bytes) = items[0].to_byte_string_bytes()
            && let Ok(hash) = UInt160::from_bytes(&bytes)
        {
            self.contract_hash = hash;
        }

        if let Some(bytes) = items[1].to_byte_string_bytes()
            && let Ok(method) = String::from_utf8(bytes)
        {
            self.method = method;
        }

        if let Some(count) = stack_value_to_u32(&items[2]) {
            self.arg_count = count;
        }

        if let Some(fee) = items[3].to_bigint().and_then(|value| value.to_i64()) {
            self.fixed_fee = fee;
        }

        Ok(())
    }
}

impl PolicyContract {
    fn serialize_whitelisted_contract(whitelisted: &WhitelistedContract) -> Result<Vec<u8>> {
        BinarySerializer::serialize_stack_value(
            &whitelisted.to_stack_value(),
            &ExecutionEngineLimits::default(),
        )
        .map_err(|e| Error::native_contract(format!("Failed to serialize whitelist info: {e}")))
    }

    fn deserialize_whitelisted_contract(bytes: &[u8]) -> Result<WhitelistedContract> {
        let stack_value = BinarySerializer::deserialize_stack_value(bytes).map_err(|e| {
            Error::native_contract(format!("Failed to deserialize whitelist info: {e}"))
        })?;

        let mut whitelist = WhitelistedContract::default();
        whitelist.from_stack_value(stack_value).map_err(|e| {
            Error::native_contract(format!("Failed to deserialize WhitelistedContract: {e}"))
        })?;
        Ok(whitelist)
    }
}

/// The Policy native contract.
#[derive(Debug)]
pub struct PolicyContract {
    id: i32,
    hash: UInt160,
    methods: &'static [NativeMethod],
}

impl PolicyContract {
    const ID: i32 = -7;
    const CPU_FEE: i64 = 1 << 15;

    /// The default execution fee factor.
    pub const DEFAULT_EXEC_FEE_FACTOR: u32 = 30;

    /// The default storage price.
    pub const DEFAULT_STORAGE_PRICE: u32 = 100_000;

    /// The default network fee per byte of transactions.
    /// In the unit of datoshi, 1 datoshi = 1e-8 GAS.
    pub const DEFAULT_FEE_PER_BYTE: u32 = 1_000;

    /// The default fee for attributes.
    pub const DEFAULT_ATTRIBUTE_FEE: u32 = 0;

    /// The default fee for `NotaryAssisted` attribute after Echidna.
    pub const DEFAULT_NOTARY_ASSISTED_ATTRIBUTE_FEE: u32 = 10_000_000;

    /// Maximum execution fee factor committee can set.
    pub const MAX_EXEC_FEE_FACTOR: u32 = 100;

    /// Maximum attribute fee committee can set (1 GAS in datoshi).
    pub const MAX_ATTRIBUTE_FEE: u32 = 1_000_000_000;

    /// Maximum storage price committee can set.
    pub const MAX_STORAGE_PRICE: u32 = 10_000_000;

    /// Maximum block generation time committee can set in milliseconds.
    pub const MAX_MILLISECONDS_PER_BLOCK: u32 = 30_000;

    /// Maximum MaxValidUntilBlockIncrement committee can set.
    pub const MAX_MAX_VALID_UNTIL_BLOCK_INCREMENT: u32 = 86_400;

    /// Maximum MaxTraceableBlocks committee can set.
    pub const MAX_MAX_TRACEABLE_BLOCKS: u32 = 2_102_400;

    /// The maximum `TemporaryStorageMaxTTL` value that the committee can set.
    /// It is set to be 365 days in milliseconds.
    pub const MAX_TEMPORARY_STORAGE_MAX_TTL: u64 = 365 * 24 * 60 * 60 * 1_000;

    /// Required waiting time before recoverFund can execute (milliseconds).
    const REQUIRED_TIME_FOR_RECOVER_FUND_MS: u64 = 365 * 24 * 60 * 60 * 1_000;

    // Whitelist fee contracts prefix
    const PREFIX_WHITELISTED_FEE_CONTRACTS: u8 = 16;

    const PREFIX_BLOCKED_ACCOUNT: u8 = 15;
    const PREFIX_FEE_PER_BYTE: u8 = 10;
    const PREFIX_EXEC_FEE_FACTOR: u8 = 18;
    const PREFIX_STORAGE_PRICE: u8 = 19;
    const PREFIX_ATTRIBUTE_FEE: u8 = 20;
    const PREFIX_MILLISECONDS_PER_BLOCK: u8 = 21;
    const PREFIX_MAX_VALID_UNTIL_BLOCK_INCREMENT: u8 = 22;
    const PREFIX_MAX_TRACEABLE_BLOCKS: u8 = 23;
    /// Storage prefix for the TemporaryStorage maximum TTL.
    const PREFIX_TEMP_STORAGE_MAX_TTL: u8 = 24;
    /// Storage prefix for committee-activated hardfork heights.
    /// Key: raw case-sensitive hardfork name (e.g. `Iara`). Value: activation block height.
    const PREFIX_HARDFORK: u8 = 25;

    const MILLISECONDS_PER_BLOCK_CHANGED_EVENT_NAME: &'static str = "MillisecondsPerBlockChanged";
    const HARDFORK_ACTIVATION_SCHEDULED_EVENT_NAME: &'static str = "HardforkActivationScheduled";
    const ACCOUNT_BLOCKED_EVENT_NAME: &'static str = "AccountBlocked";
    const ACCOUNT_UNBLOCKED_EVENT_NAME: &'static str = "AccountUnblocked";

    /// Creates a new Policy contract.
    ///
    /// Hash: `0xcc5e4edd9f5f8dba8bb65734541df7a1c081c67b`.
    pub fn new() -> Self {
        super::stateless_native_contract!(
            PolicyContract,
            "0xcc5e4edd9f5f8dba8bb65734541df7a1c081c67b"
        )
    }
}

// Include implementation files
mod account;
mod getters;
mod hardfork_ops;
mod helpers;
mod metadata;
mod native_impl;
mod setters;
mod snapshot;

#[cfg(test)]
mod tests;
