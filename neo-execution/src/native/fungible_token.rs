//! Fungible token base trait implementation.
//!
//! Migrated from `neo-core/src/smart_contract/native/fungible_token.rs`.
//!
//! This module provides the base trait for NEP-17 compatible tokens,
//! equivalent to the C# FungibleToken\<TState> abstract class. Both
//! [`GasToken`] and
//! [`NeoToken`] implement this trait.
//!
//! Import adaptation:
//! - `crate::UInt160` → `neo_primitives::UInt160`
//! - `crate::error::{CoreError, CoreResult}` → `crate::error::{...}`
//! - `crate::neo_vm::StackItem` → `neo_vm::StackItem`
//! - `crate::smart_contract::application_engine::ApplicationEngine` → `crate::application_engine::ApplicationEngine`
//! - `crate::smart_contract::native::NativeContract` → `super::NativeContract`
//! - `crate::smart_contract::native::method_macros::neo_native_methods` → `super::method_macros::neo_native_methods`
//! - `crate::smart_contract::native::native_contract::NativeMethod` → `super::native_contract::NativeMethod`

use super::NativeContract;
use super::method_macros::neo_native_methods;
use super::native_contract::NativeMethod;
use crate::application_engine::ApplicationEngine;
use neo_vm::binary_serializer::BinarySerializer;
use crate::error::CoreError as Error;
use crate::error::CoreResult as Result;
use crate::native::helpers::{decode_bigint, encode_bigint, stack_item_from_payload};
use crate::native::security_fixes::PermissionValidator;
use neo_primitives::UInt160;
use neo_vm::{StackItem, StackValue};
use num_bigint::BigInt;
use num_traits::ToPrimitive;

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
        StackItem::from_byte_string(addr.as_byte_slice().as_slice())
    });
    let to_item = to.map_or_else(StackItem::null, |addr| {
        StackItem::from_byte_string(addr.as_byte_slice().as_slice())
    });
    let amount_item = match amount.to_i64() {
        Some(v) => StackItem::from_i64(v),
        None => StackItem::from_int(amount.clone()),
    };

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

    /// Encodes a `BigInt` amount to little-endian signed bytes (C# compatible).
    ///
    /// Kept as a trait method so implementations name the amount encoding
    /// through the trait; the byte sequence itself is owned by
    /// `encode_bigint`.
    fn ft_encode_amount(value: &BigInt) -> Vec<u8>
    where
        Self: Sized,
    {
        encode_bigint(value)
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

    /// Parses the shared NEP-17 transfer argument tuple `(from, to, amount, data)`
    /// (C# `FungibleToken.Transfer` argument handling): rejects a wrong argument
    /// count with the caller's expected-arguments message and a negative amount.
    fn ft_parse_transfer_args(
        engine: &ApplicationEngine,
        args: &[Vec<u8>],
        expected: &str,
    ) -> Result<(UInt160, UInt160, BigInt, StackItem)>
    where
        Self: Sized,
    {
        if args.len() != 4 {
            return Err(Error::native_contract(expected.to_string()));
        }

        let from = Self::ft_read_account(&args[0])?;
        let to = Self::ft_read_account(&args[1])?;
        let amount = decode_bigint(&args[2]);
        let data_item = engine
            .native_any_arg(3)
            .cloned()
            .unwrap_or_else(|| stack_item_from_payload(&args[3]));

        // Validate amount is non-negative
        PermissionValidator::validate_non_negative(&amount, "Transfer amount")?;
        Ok((from, to, amount, data_item))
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

    /// Queues the NEP-17 `onNEP17Payment` callback on `to` when `to` is a
    /// deployed contract; plain accounts receive no callback (C#
    /// `FungibleToken.PostTransferAsync`). `data` is the recipient's `data`
    /// argument as decoded by `super::helpers::stack_item_from_payload`.
    fn ft_queue_nep17_payment(
        &self,
        engine: &mut ApplicationEngine,
        to: &UInt160,
        from: Option<&UInt160>,
        amount: &BigInt,
        data: StackItem,
    ) -> Result<()> {
        let is_contract = engine.is_deployed_contract_cached(to)?;
        if is_contract {
            let from_item = from.map_or_else(StackItem::null, |addr| {
                StackItem::from_byte_string(addr.as_byte_slice().as_slice())
            });
            let amount_item = match amount.to_i64() {
                Some(v) => StackItem::from_i64(v),
                None => StackItem::from_int(amount.clone()),
            };
            engine.queue_contract_call_from_native(
                self.hash(),
                *to,
                "onNEP17Payment",
                false,
                vec![from_item, amount_item, data],
            );
        }
        Ok(())
    }

    /// Invokes `onNEP17Payment` synchronously inside an active native call when
    /// `to` is a deployed contract, matching C# `await Contract.CallFromNativeContractAsync`.
    /// Falls back to queuing when no VM script frame is active (scriptless Rust unit tests).
    fn ft_invoke_nep17_payment_inline(
        &self,
        engine: &mut ApplicationEngine,
        to: &UInt160,
        from: Option<&UInt160>,
        amount: &BigInt,
        data: StackItem,
    ) -> Result<()> {
        self.ft_invoke_nep17_payment_inline_with_vm(engine, None, to, from, amount, data)
    }

    /// Variant of [`Self::ft_invoke_nep17_payment_inline`] accepting the active
    /// scoped [`neo_vm::ExecutionEngine`] when invoked from inside a host syscall.
    fn ft_invoke_nep17_payment_inline_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        to: &UInt160,
        from: Option<&UInt160>,
        amount: &BigInt,
        data: StackItem,
    ) -> Result<()> {
        let is_contract = engine.is_deployed_contract_cached(to)?;
        if is_contract {
            let from_item = from.map_or_else(StackItem::null, |addr| {
                StackItem::from_byte_string(addr.as_byte_slice().as_slice())
            });
            let amount_item = match amount.to_i64() {
                Some(v) => StackItem::from_i64(v),
                None => StackItem::from_int(amount.clone()),
            };
            let args = vec![from_item, amount_item, data];
            if engine.invocation_stack_depth() == 0 {
                engine.queue_contract_call_from_native(
                    self.hash(),
                    *to,
                    "onNEP17Payment",
                    false,
                    args,
                );
            } else {
                crate::native::helpers::NativeHelpers::call_contract_method_with_vm(
                    engine,
                    vm,
                    &self.hash(),
                    to,
                    "onNEP17Payment",
                    false,
                    args,
                )?;
            }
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
