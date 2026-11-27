//! Fungible token base trait implementation.
//!
//! Migrated from `neo-core/src/smart_contract/native/fungible_token.rs`.
//!
//! This module provides the base trait for NEP-17 compatible tokens,
//! equivalent to the C# FungibleToken\<TState> abstract class. Both
//! [`GasToken`](super::gas_token::GasToken) and
//! [`NeoToken`](super::neo_token::NeoToken) implement this trait.
//!
//! Import adaptation:
//! - `crate::UInt160` → `neo_primitives::UInt160`
//! - `crate::error::{CoreError, CoreResult}` → `neo_smart_contract::error::{...}`
//! - `crate::neo_vm::StackItem` → `neo_vm::StackItem`
//! - `crate::smart_contract::application_engine::ApplicationEngine` → `neo_smart_contract::application_engine::ApplicationEngine`
//! - `crate::smart_contract::native::NativeContract` → `super::NativeContract`
//! - `crate::smart_contract::native::method_macros::neo_native_methods` → `super::method_macros::neo_native_methods`
//! - `crate::smart_contract::native::native_contract::NativeMethod` → `super::native_contract::NativeMethod`

use super::NativeContract;
use super::method_macros::neo_native_methods;
use super::native_contract::NativeMethod;
use crate::native::helpers::encode_bigint;
use neo_primitives::UInt160;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::binary_serializer::BinarySerializer;
use neo_smart_contract::error::CoreError as Error;
use neo_smart_contract::error::CoreResult as Result;
use neo_vm::{StackItem, StackValue};
use num_bigint::BigInt;

/// Prefix for storing total supply in storage.
pub const PREFIX_TOTAL_SUPPLY: u8 = 11;

/// Prefix for storing account states in storage.
pub const PREFIX_ACCOUNT: u8 = 20;

/// Emits the `Transfer` notification for a token contract.
///
/// Single definition of the notification shape `[from, to, amount]`: absent
/// addresses become `null` items and the contract hash is explicit, matching C#
/// `FungibleToken.PostTransferAsync`. NEP-17 tokens reach it through
/// [`FungibleToken::ft_emit_transfer`]; the token-management NFT ledger calls it
/// directly because it is not itself a fungible token.
pub(crate) fn emit_transfer_notification(
    engine: &mut ApplicationEngine,
    contract_hash: UInt160,
    from: Option<&UInt160>,
    to: Option<&UInt160>,
    amount: &BigInt,
) -> Result<()> {
    let from_item = from.map_or_else(StackItem::null, |addr| {
        StackItem::from_byte_string(addr.to_bytes())
    });
    let to_item = to.map_or_else(StackItem::null, |addr| {
        StackItem::from_byte_string(addr.to_bytes())
    });
    let amount_item = StackItem::from_int(amount.clone());

    engine
        .send_notification(
            contract_hash,
            "Transfer".to_string(),
            vec![from_item, to_item, amount_item],
        )
        .map_err(Error::native_contract)?;

    Ok(())
}

/// Base trait for fungible tokens compatible with NEP-17.
///
/// Equivalent to C# `FungibleToken<TState>` abstract class.  Implementors
/// must provide the token-specific constants (`ft_symbol`, `ft_decimals`)
/// and snapshot-level queries (`ft_total_supply`, `ft_balance_of`).
///
/// Default methods supply the shared encoding helpers, Transfer event
/// emission, argument parsing, and NEP-17 method descriptor generation
/// that would otherwise be copy-pasted across GasToken and NeoToken.
pub trait FungibleToken: NativeContract {
    // ------------------------------------------------------------------
    // Required: token-specific constants / queries
    // ------------------------------------------------------------------

    /// The symbol of the token (e.g. "GAS", "NEO").
    fn ft_symbol(&self) -> &str;

    /// The number of decimal places (e.g. 8 for GAS, 0 for NEO).
    fn ft_decimals(&self) -> u8;

    /// Reads the total supply from the current engine snapshot.
    fn ft_total_supply(&self, engine: &ApplicationEngine) -> Result<BigInt>;

    /// Reads the balance of `account` from the current engine snapshot.
    fn ft_balance_of(&self, engine: &ApplicationEngine, account: &UInt160) -> Result<BigInt>;

    // ------------------------------------------------------------------
    // Provided: shared helpers
    // ------------------------------------------------------------------

    /// The display factor: `10^decimals`.
    fn ft_factor(&self) -> BigInt {
        BigInt::from(10).pow(self.ft_decimals() as u32)
    }

    /// Encodes a `BigInt` amount to little-endian signed bytes (C# compatible).
    ///
    /// Kept as a trait method so implementations name the amount encoding
    /// through the trait; the byte sequence itself is owned by
    /// [`encode_bigint`].
    fn ft_encode_amount(value: &BigInt) -> Vec<u8>
    where
        Self: Sized,
    {
        encode_bigint(value)
    }

    /// Decodes little-endian signed bytes to a `BigInt`.
    fn ft_decode_amount(data: &[u8]) -> BigInt
    where
        Self: Sized,
    {
        BigInt::from_signed_bytes_le(data)
    }

    /// Parses a 20-byte account argument into a `UInt160`.
    fn ft_read_account(data: &[u8]) -> Result<UInt160>
    where
        Self: Sized,
    {
        if data.len() != 20 {
            return Err(Error::native_contract(
                "Account argument must be 20 bytes".to_string(),
            ));
        }
        UInt160::from_bytes(data).map_err(|err| Error::native_contract(err.to_string()))
    }

    /// Builds the storage key suffix for an account balance.
    fn ft_account_storage_key(&self, account: &UInt160) -> Vec<u8> {
        let mut key = vec![PREFIX_ACCOUNT];
        key.extend_from_slice(&account.as_bytes());
        key
    }

    /// Builds the storage key suffix for total supply.
    fn ft_total_supply_storage_key(&self) -> Vec<u8> {
        vec![PREFIX_TOTAL_SUPPLY]
    }

    /// Invokes the shared read-only NEP-17 methods implemented by every
    /// fungible native token.
    fn ft_invoke_standard_read(
        &self,
        engine: &ApplicationEngine,
        method: &str,
        args: &[Vec<u8>],
    ) -> Option<Result<Vec<u8>>>
    where
        Self: Sized,
    {
        match method {
            "symbol" => Some(Ok(self.ft_symbol().as_bytes().to_vec())),
            "decimals" => Some(Ok(vec![self.ft_decimals()])),
            "totalSupply" => Some(
                self.ft_total_supply(engine)
                    .map(|amount| Self::ft_encode_amount(&amount)),
            ),
            "balanceOf" => Some(self.ft_invoke_balance_of(engine, args)),
            _ => None,
        }
    }

    /// Invokes the shared NEP-17 `balanceOf` implementation.
    fn ft_invoke_balance_of(&self, engine: &ApplicationEngine, args: &[Vec<u8>]) -> Result<Vec<u8>>
    where
        Self: Sized,
    {
        if args.len() != 1 {
            return Err(Error::native_contract(
                "balanceOf expects exactly one argument".to_string(),
            ));
        }

        let account = Self::ft_read_account(&args[0])?;
        self.ft_balance_of(engine, &account)
            .map(|balance| Self::ft_encode_amount(&balance))
    }

    /// Emits a NEP-17 `Transfer` event.
    ///
    /// This is the canonical implementation matching C#
    /// `FungibleToken.PostTransferAsync`.  Both GasToken and NeoToken
    /// emit the event in exactly the same way.
    fn ft_emit_transfer(
        &self,
        engine: &mut ApplicationEngine,
        from: Option<&UInt160>,
        to: Option<&UInt160>,
        amount: &BigInt,
    ) -> Result<()> {
        emit_transfer_notification(engine, self.hash(), from, to, amount)
    }

    /// Validates basic transfer parameters (non-negative amount).
    fn ft_validate_amount(amount: &BigInt) -> Result<()>
    where
        Self: Sized,
    {
        if amount < &BigInt::from(0) {
            return Err(Error::native_contract(
                "Transfer amount cannot be negative".to_string(),
            ));
        }
        Ok(())
    }

    /// Generates the five standard NEP-17 method descriptors that every
    /// fungible token must expose: `symbol`, `decimals`, `totalSupply`,
    /// `balanceOf`, and `transfer`.
    ///
    /// Token implementations can call this from their constructor and
    /// append any token-specific methods afterwards.
    fn ft_nep17_methods() -> Vec<NativeMethod>
    where
        Self: Sized,
    {
        neo_native_methods![
            safe "symbol",
            fee = 0,
            flags = [],
            params = [],
            returns = String;
            safe "decimals",
            fee = 0,
            flags = [],
            params = [],
            returns = Integer;
            safe "totalSupply",
            fee = 1 << 15,
            flags = [READ_STATES],
            params = [],
            returns = Integer;
            safe "balanceOf",
            fee = 1 << 15,
            flags = [READ_STATES],
            params = [Hash160],
            returns = Integer,
            names = ["account"];
            unsafe "transfer",
            fee = 1 << 17,
            flags = [ALL],
            params = [Hash160, Hash160, Integer, Any],
            returns = Boolean,
            storage_fee = 50,
            names = ["from", "to", "amount", "data"];
        ]
    }
}

/// Reads the balance out of a stored account value.
///
/// A fungible token stores an account either as a serialized struct whose first
/// entry is the balance (`NeoAccountState`, `GasToken` accounts since the
/// hardforks that added fields to them) or as the bare little-endian signed
/// balance bytes of [`FungibleToken::ft_encode_amount`]. Only a struct is read
/// through the serializer, the same order `GasToken` reads its accounts: a bare
/// value is never mistaken for another item type that happens to share its
/// leading byte.
pub fn decode_account_balance(bytes: &[u8]) -> Result<BigInt> {
    if bytes.is_empty() {
        return Ok(BigInt::from(0));
    }
    if let Ok(StackValue::Struct(entries)) = BinarySerializer::deserialize_stack_value(bytes)
        && let Some(balance) = entries.first()
    {
        return match balance {
            StackValue::Integer(balance) => Ok(BigInt::from(*balance)),
            StackValue::BigInteger(bytes) | StackValue::ByteString(bytes) if bytes.len() <= 32 => {
                Ok(BigInt::from_signed_bytes_le(bytes))
            }
            _ => Err(Error::native_contract(
                "account state struct carries no balance".to_string(),
            )),
        };
    }
    Ok(BigInt::from_signed_bytes_le(bytes))
}

/// Account state for fungible tokens.
pub trait TokenAccountState: Clone + Default {
    /// Gets the balance of this account.
    fn balance(&self) -> &BigInt;

    /// Sets the balance of this account.
    fn set_balance(&mut self, balance: BigInt);

    /// Gets the last update height.
    fn last_update_height(&self) -> u32;

    /// Sets the last update height.
    fn set_last_update_height(&mut self, height: u32);
}

/// Default implementation of token account state.
#[derive(Debug, Clone, Default)]
pub struct DefaultTokenAccountState {
    /// The balance of the account.
    pub balance: BigInt,
    /// The last block height at which the balance was updated.
    pub last_update_height: u32,
}

impl TokenAccountState for DefaultTokenAccountState {
    fn balance(&self) -> &BigInt {
        &self.balance
    }

    fn set_balance(&mut self, balance: BigInt) {
        self.balance = balance;
    }

    fn last_update_height(&self) -> u32 {
        self.last_update_height
    }

    fn set_last_update_height(&mut self, height: u32) {
        self.last_update_height = height;
    }
}
