//! TokenManagement native contract implementation.
//!
//! This module provides the TokenManagement native contract which manages
//! token metadata and operations on the Neo blockchain.
//!
//! Migrated from `neo-core/src/smart_contract/native/token_management/mod.rs`.
//! Import roots move to their owning crates (`neo_primitives`, `neo_protocol`,
//! `neo_storage`, `neo_smart_contract`, `neo_vm`); the sibling native leaves are
//! reached through `super::` (i.e. `crate::native::`). This module is standalone
//! library code and is intentionally not registered in the standard registry.

use super::helpers::{parse_bool_arg, parse_uint160_arg};
use super::{NativeContract, NativeMethod};
use neo_primitives::FindOptions;
use neo_primitives::UInt160;
use neo_protocol::Hardfork;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::error::CoreError;
use neo_smart_contract::error::CoreResult;
use neo_smart_contract::error::ToNativeError;
use neo_smart_contract::impl_native_contract;
use neo_smart_contract::iterators::StorageIterator;
use neo_storage::StorageItem;
use neo_storage::StorageKey;
use neo_storage::persistence::SeekDirection;
use num_bigint::BigInt;
use num_traits::Signed;
use num_traits::ToPrimitive;
use num_traits::Zero;

mod events;
mod ids;
mod indexes;
mod methods;
mod nft;
mod stack_value;
mod state;
mod storage;
pub use crate::native::account_state::AccountState;
pub use state::{NFTState, TokenState, TokenType};

const ID: i32 = -12;
const PREFIX_TOKEN_STATE: u8 = 10;
const PREFIX_ACCOUNT_STATE: u8 = 12;

const NFT_INDEX_KEY_SIZE: usize = 1 + 20 + 20;

const PREFIX_NFT_UNIQUE_ID_SEED: u8 = 15;
const PREFIX_NFT_STATE: u8 = 8;
const PREFIX_NFT_OWNER_UNIQUE_ID_INDEX: u8 = 21;
const PREFIX_NFT_ASSET_ID_UNIQUE_ID_INDEX: u8 = 23;

/// The TokenManagement native contract (active from the Faun hardfork) for
/// registering and querying fungible and non-fungible token state.
#[derive(Debug, Clone)]
pub struct TokenManagement {
    methods: Vec<NativeMethod>,
}

impl TokenManagement {
    /// Creates a new TokenManagement instance with its native method table.
    pub fn new() -> Self {
        Self {
            methods: Self::native_methods(),
        }
    }
}

neo_storage::impl_default_via_new!(TokenManagement);

impl NativeContract for TokenManagement {
    impl_native_contract!(
        UInt160::from([
            0xae, 0x00, 0xc5, 0x7d, 0xae, 0xb2, 0x0f, 0x9b, 0x65, 0x4f, 0x32, 0x65, 0xa9, 0x18,
            0xf4, 0x4a, 0x8a, 0x40, 0xe0, 0x49,
        ]),
        "TokenManagement",
        methods
    );

    fn id(&self) -> i32 {
        ID
    }

    fn active_in(&self) -> Option<Hardfork> {
        Some(Hardfork::HfFaun)
    }

    fn supported_standards_with(
        &self,
        _hf_checker: &dyn Fn(Hardfork, u32) -> bool,
        _block_height: u32,
    ) -> Vec<String> {
        Vec::new()
    }

    fn activations(&self) -> Vec<Hardfork> {
        vec![Hardfork::HfFaun]
    }
}

impl TokenManagement {
    fn invoke_get_token_info(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        if args.len() != 1 {
            return Err(CoreError::native_contract(
                "TokenManagement.getTokenInfo: invalid arguments",
            ));
        }

        let asset_id = parse_uint160_arg(&args[0], "asset ID")?;

        let Some(token_state) = self.get_token_state(engine, &asset_id)? else {
            return Err(CoreError::native_contract(
                "TokenManagement.getTokenInfo: token not found",
            ));
        };

        let bytes =
            Self::serialize_storage_stack_value(&token_state.to_stack_value()).native_err()?;
        Ok(bytes)
    }

    fn invoke_balance_of(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        let (asset_id, account) = Self::parse_asset_and_account_args("balanceOf", args)?;

        let Some(account_state) = self.get_account_state(engine, &asset_id, &account)? else {
            return Ok(vec![0]);
        };

        let bytes = account_state.balance.to_signed_bytes_le();
        Ok(bytes)
    }

    fn invoke_get_assets_of_owner(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        if args.len() != 1 {
            return Err(CoreError::native_contract(
                "TokenManagement.getAssetsOfOwner: invalid arguments",
            ));
        }

        let account = parse_uint160_arg(&args[0], "account")?;

        let prefix = StorageKey::create(ID, PREFIX_ACCOUNT_STATE);
        let entries: Vec<(StorageKey, StorageItem)> = engine
            .snapshot_cache()
            .find(Some(&prefix), SeekDirection::Forward)
            .collect();

        let filtered: Vec<(StorageKey, StorageItem)> = entries
            .into_iter()
            .filter(|(key, _)| {
                let suffix = key.suffix();
                if suffix.len() < 1 + 20 + 20 {
                    return false;
                }
                let account_from_key = UInt160::from_bytes(&suffix[1..21]).ok();
                account_from_key == Some(account)
            })
            .collect();

        let options = FindOptions::RemovePrefix | FindOptions::DeserializeValues;
        let iterator = StorageIterator::new(filtered, 1, options);
        let iterator_id = engine.store_storage_iterator(iterator).native_err()?;

        Ok(iterator_id.to_le_bytes().to_vec())
    }

    fn invoke_create(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        if args.len() != 7 {
            return Err(CoreError::native_contract(
                "TokenManagement.create: invalid arguments",
            ));
        }

        let token_type = match BigInt::from_signed_bytes_le(&args[0]).to_u8() {
            Some(0) => TokenType::Fungible,
            Some(1) => TokenType::NonFungible,
            _ => {
                return Err(CoreError::native_contract(
                    "TokenManagement.create: invalid token type",
                ));
            }
        };

        let owner = parse_uint160_arg(&args[1], "owner")?;
        let caller = engine.calling_script_hash();
        if caller != owner && !engine.check_witness_hash(&owner)? {
            return Err(CoreError::native_contract(
                "TokenManagement.create: unauthorized owner",
            ));
        }

        let name = String::from_utf8_lossy(&args[2]).to_string();
        let symbol = String::from_utf8_lossy(&args[3]).to_string();

        let decimals = if args[4].is_empty() {
            0
        } else {
            BigInt::from_signed_bytes_le(&args[4])
                .to_u8()
                .ok_or_else(|| CoreError::native_contract("Invalid decimals"))?
        };

        let max_supply = BigInt::from_signed_bytes_le(&args[5]);
        // Neo converts Boolean arguments through StackItem truthiness, so any
        // non-zero integer value (e.g. Integer(256) encoded as [0x00, 0x01]) is true.
        let mintable = parse_bool_arg(&args[6]);

        let asset_id = TokenManagement::get_asset_id(&owner, &name);

        let context = engine.get_native_storage_context(&self.hash())?;

        if self.get_token_state(engine, &asset_id)?.is_some() {
            return Err(CoreError::native_contract(
                "TokenManagement.create: token already exists",
            ));
        }

        let mintable_address = if mintable { Some(owner) } else { None };

        let token_state = TokenState {
            token_type,
            owner,
            name,
            symbol,
            decimals,
            total_supply: BigInt::zero(),
            max_supply,
            mintable_address,
        };

        self.put_token_state(&context, engine, &asset_id, &token_state)?;

        self.emit_created_event(engine, &asset_id, &token_type)?;

        Ok(asset_id.to_bytes().clone())
    }

    /// Decodes the `(asset ID, account, amount)` arguments that `mint` and
    /// `burn` share. The amount defaults to 1 and may not be negative.
    fn parse_supply_change_args(
        method: &str,
        args: &[Vec<u8>],
    ) -> CoreResult<(UInt160, UInt160, BigInt)> {
        if !(2..=3).contains(&args.len()) {
            return Err(CoreError::native_contract(format!(
                "TokenManagement.{method}: invalid arguments"
            )));
        }

        let asset_id = parse_uint160_arg(&args[0], "asset ID")?;
        let account = parse_uint160_arg(&args[1], "account")?;
        let amount = if args.len() > 2 {
            BigInt::from_signed_bytes_le(&args[2])
        } else {
            BigInt::from(1)
        };

        if amount.is_negative() {
            return Err(CoreError::native_contract(format!(
                "TokenManagement.{method}: amount cannot be negative"
            )));
        }
        Ok((asset_id, account, amount))
    }

    /// Decodes the `(asset ID, account)` arguments that `balanceOf` and
    /// `mintNFT` share.
    fn parse_asset_and_account_args(
        method: &str,
        args: &[Vec<u8>],
    ) -> CoreResult<(UInt160, UInt160)> {
        if args.len() != 2 {
            return Err(CoreError::native_contract(format!(
                "TokenManagement.{method}: invalid arguments"
            )));
        }

        let asset_id = parse_uint160_arg(&args[0], "asset ID")?;
        let account = parse_uint160_arg(&args[1], "account")?;
        Ok((asset_id, account))
    }

    fn invoke_mint(&self, engine: &mut ApplicationEngine, args: &[Vec<u8>]) -> CoreResult<Vec<u8>> {
        let (asset_id, account, amount) = Self::parse_supply_change_args("mint", args)?;

        let context = engine.get_native_storage_context(&self.hash())?;

        let Some(mut token_state) = self.get_token_state(engine, &asset_id)? else {
            return Err(CoreError::native_contract(
                "TokenManagement.mint: token not found",
            ));
        };

        if token_state.token_type != TokenType::Fungible {
            return Err(CoreError::native_contract(
                "TokenManagement.mint: asset is not fungible",
            ));
        }

        if token_state.max_supply > BigInt::zero()
            && token_state.total_supply.clone() + &amount > token_state.max_supply
        {
            return Err(CoreError::native_contract(
                "TokenManagement.mint: max supply exceeded",
            ));
        }

        if let Some(ref mintable_address) = token_state.mintable_address {
            let caller = engine.calling_script_hash();
            if caller != *mintable_address && !engine.check_witness_hash(mintable_address)? {
                return Ok(vec![0]);
            }
        } else {
            return Err(CoreError::native_contract(
                "TokenManagement.mint: token is not mintable",
            ));
        }

        let mut account_state = self
            .get_account_state(engine, &asset_id, &account)?
            .unwrap_or_default();

        account_state.balance += &amount;
        token_state.total_supply += &amount;

        self.write_account_state(&context, engine, &account, &asset_id, &account_state)?;

        self.put_token_state(&context, engine, &asset_id, &token_state)?;

        self.emit_transfer_event(engine, None, Some(&account), &amount)?;

        Ok(vec![1])
    }

    fn invoke_burn(&self, engine: &mut ApplicationEngine, args: &[Vec<u8>]) -> CoreResult<Vec<u8>> {
        let (asset_id, account, amount) = Self::parse_supply_change_args("burn", args)?;

        let caller = engine.calling_script_hash();
        if caller != account && !engine.check_witness_hash(&account)? {
            return Ok(vec![0]);
        }

        let context = engine.get_native_storage_context(&self.hash())?;

        let Some(mut token_state) = self.get_token_state(engine, &asset_id)? else {
            return Err(CoreError::native_contract(
                "TokenManagement.burn: token not found",
            ));
        };

        if token_state.token_type != TokenType::Fungible {
            return Err(CoreError::native_contract(
                "TokenManagement.burn: asset is not fungible",
            ));
        }

        let Some(mut account_state) = self.get_account_state(engine, &asset_id, &account)? else {
            return Ok(vec![0]);
        };

        if account_state.balance < amount {
            return Err(CoreError::native_contract(
                "TokenManagement.burn: insufficient balance",
            ));
        }

        account_state.balance -= &amount;
        token_state.total_supply -= &amount;

        if account_state.balance.is_zero() {
            let asset_key = Self::account_state_key_suffix(&account, &asset_id);
            engine.delete_storage_item(&context, &asset_key)?;
        } else {
            self.write_account_state(&context, engine, &account, &asset_id, &account_state)?;
        }

        self.put_token_state(&context, engine, &asset_id, &token_state)?;

        self.emit_transfer_event(engine, Some(&account), None, &amount)?;

        Ok(vec![1])
    }

    fn invoke_transfer(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        if args.len() != 5 {
            return Err(CoreError::native_contract(
                "TokenManagement.transfer: invalid arguments",
            ));
        }

        let asset_id = parse_uint160_arg(&args[0], "asset ID")?;
        let from = parse_uint160_arg(&args[1], "from address")?;
        let to = parse_uint160_arg(&args[2], "to address")?;

        let amount = BigInt::from_signed_bytes_le(&args[3]);

        if amount.is_negative() {
            return Err(CoreError::native_contract(
                "TokenManagement.transfer: amount cannot be negative",
            ));
        }

        let caller = engine.calling_script_hash();
        if from != caller && !engine.check_witness_hash(&from)? {
            return Ok(vec![0]);
        }

        let context = engine.get_native_storage_context(&self.hash())?;

        let Some(token_state) = self.get_token_state(engine, &asset_id)? else {
            return Err(CoreError::native_contract(
                "TokenManagement.transfer: token not found",
            ));
        };
        if token_state.token_type != TokenType::Fungible {
            return Err(CoreError::native_contract(
                "TokenManagement.transfer: asset is not fungible",
            ));
        }

        if amount.is_zero() {
            self.emit_transfer_event(engine, Some(&from), Some(&to), &amount)?;
            return Ok(vec![1]);
        }

        let Some(from_state) = self.get_account_state(engine, &asset_id, &from)? else {
            return Ok(vec![0]);
        };

        if from_state.balance < amount {
            return Ok(vec![0]);
        }

        if from == to {
            self.emit_transfer_event(engine, Some(&from), Some(&to), &amount)?;
            return Ok(vec![1]);
        }

        let mut from_balance = from_state.balance;
        from_balance -= &amount;

        let to_state = self
            .get_account_state(engine, &asset_id, &to)?
            .unwrap_or_default();
        let mut to_balance = to_state.balance;
        to_balance += &amount;

        if from_balance.is_zero() {
            let from_key = Self::account_state_key_suffix(&from, &asset_id);
            engine.delete_storage_item(&context, &from_key)?;
        } else {
            let from_state = AccountState::with_balance(from_balance);
            self.write_account_state(&context, engine, &from, &asset_id, &from_state)?;
        }

        let to_state = AccountState::with_balance(to_balance);
        self.write_account_state(&context, engine, &to, &asset_id, &to_state)?;

        self.emit_transfer_event(engine, Some(&from), Some(&to), &amount)?;

        Ok(vec![1])
    }
}

#[cfg(test)]
mod tests;
