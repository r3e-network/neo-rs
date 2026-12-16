//!
//! neo_token/mod.rs - NEO native token contract
//!
//! This module implements the NEO native token contract, which is the governance
//! token of the Neo N3 blockchain. It handles:
//! - NEP-17 fungible token standard (transfer, balanceOf, etc.)
//! - Validator candidate registration and voting
//! - Committee management and elections
//! - GAS reward distribution to voters and committee members
//!
//! Migrated from `neo-core/src/smart_contract/native/neo_token/mod.rs`.
//! Import adaptation applied per task-120 mapping. Sibling `super::*` references
//! are preserved because the module nesting under `native/` is unchanged;
//! `crate::smart_contract::native::*` becomes `crate::native::*`.

use super::{
    fungible_token::{FungibleToken, PREFIX_ACCOUNT},
    gas_token::GasToken,
    helpers::{NativeHelpers, serialize_stack_value_native},
    native_contract::{NativeContract, NativeMethod},
    policy_contract::PolicyContract,
};
use crate::native::ledger_contract::LedgerContract;
use neo_cryptography::ECPoint;
use neo_primitives::UInt160;
use neo_protocol::Hardfork;
use neo_protocol::ProtocolSettings;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::binary_serializer::BinarySerializer;
use neo_smart_contract::contract::Contract;
use neo_smart_contract::error::{CoreError, CoreResult, ToNativeError};
use neo_smart_contract::helper::Helper;
use neo_smart_contract::storage_context::StorageContext;
use neo_smart_contract::storage_item::StorageItemExt;
use neo_storage::StorageItem;
use neo_storage::StorageKey;
use neo_storage::persistence::{
    read_only_store::ReadOnlyStoreGeneric, seek_direction::SeekDirection,
};
use neo_vm::StackItem;
use neo_vm::StackValue;
use num_bigint::BigInt;
use num_traits::{Signed, ToPrimitive, Zero};
use std::sync::LazyLock;

static NEO_HASH: LazyLock<UInt160> =
    LazyLock::new(|| Helper::get_contract_hash(&UInt160::zero(), 0, "NeoToken"));

/// NEO native token contract implementation.
///
/// This type exposes the canonical identifiers used throughout the node and
/// wires the NEP-17 surface alongside governance and committee management.
#[derive(Debug)]
pub struct NeoToken {
    methods: &'static [NativeMethod],
}

neo_storage::impl_default_via_new!(NeoToken);

// Constants
impl NeoToken {
    /// Native contract identifier for NeoToken (-5).
    pub const ID: i32 = -5;
    const SYMBOL: &'static str = "NEO";
    const DECIMALS: u8 = 0;
    const NAME: &'static str = "NeoToken";

    /// Returns the well-known script hash of the NeoToken native contract.
    #[inline]
    pub fn contract_hash() -> UInt160 {
        *NEO_HASH
    }
    const TOTAL_SUPPLY: i64 = 100_000_000;
    const PREFIX_VOTERS_COUNT: u8 = 1;
    const PREFIX_COMMITTEE: u8 = 14;
    const PREFIX_CANDIDATE: u8 = 33;
    const PREFIX_VOTER_REWARD_PER_COMMITTEE: u8 = 23;
    const PREFIX_GAS_PER_BLOCK: u8 = 29;
    const PREFIX_REGISTER_PRICE: u8 = 13;
    const NEO_HOLDER_REWARD_RATIO: i64 = 10;
    const COMMITTEE_REWARD_RATIO: i64 = 10;
    const VOTER_REWARD_RATIO: i64 = 80;
    const DATOSHI_FACTOR: i64 = 100_000_000;
    /// Default register price: 1000 GAS in datoshi.
    const DEFAULT_REGISTER_PRICE: i64 = 100_000_000_000;

    /// Returns `true` if `block_index` triggers a committee refresh.
    #[inline]
    pub fn should_refresh_committee_at(block_index: u32, committee_count: usize) -> bool {
        Self::should_refresh_committee(block_index, committee_count)
    }

    /// Computes the committee reward (`10%` of `gas_per_block`) when it fits in `i128`.
    #[inline]
    pub fn committee_reward_i128(gas_per_block: &BigInt) -> Option<i128> {
        gas_per_block
            .to_i128()?
            .checked_mul(i128::from(Self::COMMITTEE_REWARD_RATIO))
            .map(|scaled| scaled / 100i128)
    }
}

pub use committee::CommitteeRefreshPlan;

// Include implementation files
mod bonus;
mod committee;
mod governance;
mod metadata;
mod methods;
mod native_impl;
mod nep17;
mod types;

// Re-export types for sibling modules
pub(crate) use types::{CandidateState, NeoAccountState};
