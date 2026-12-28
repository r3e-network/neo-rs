//! Notary native contract implementation.
//!
//! Mirrors the behaviour of `Neo.SmartContract.Native.Notary` exactly.
//! This contract assists with multisignature transaction forming by managing
//! GAS deposits for notary service fees.
//!
//! Migrated from `neo-core/src/smart_contract/native/notary/mod.rs`.
//!
//! # `NativeChainQueries` passthrough
//!
//! Every height fallback in this leaf keeps the `LedgerContract::new()
//! .current_index(snapshot)` snapshot read as the authoritative source and only
//! reaches for the engine-supplied [`crate::native::helpers::NativeChainQueries`] carrier when that read
//! fails. Engine-bearing methods thread the carrier through
//! `engine.chain_queries().map(|q| q.as_ref())`; snapshot-only entry points
//! (`get_notary_nodes`) take an explicit `Option<&dyn NativeChainQueries>`
//! parameter supplied by the real caller. Without a provider the historical
//! index `0` / zero-hash fallbacks are preserved.

use super::helpers::NativeHelpers;
use super::{
    NativeContract, NativeMethod, Role, gas_token::GasToken, ledger_contract::LedgerContract,
    policy_contract::PolicyContract, role_management::RoleManagement,
};
use crate::application_engine::ApplicationEngine;
use crate::application_engine::native_services::NativeChainQueries;
use crate::error::{CoreError as Error, CoreResult as Result};
use neo_cryptography::Crypto;
use neo_primitives::{UInt160, WitnessScope};
use neo_protocol::Hardfork;
use neo_protocol::payloads::{Transaction, TransactionAttributeType};
use neo_storage::StorageItem;
use neo_storage::StorageKey;
use neo_storage::persistence::PersistenceDataCache;
use neo_storage::persistence::read_only_store::ReadOnlyStoreGeneric;
use neo_vm::BinarySerializer;
use neo_vm::ExecutionEngineLimits;
use neo_vm::StackItem;
use num_bigint::BigInt;
use num_traits::{Signed, ToPrimitive, Zero};
use std::sync::Arc;

mod deposit;
mod metadata;
mod native_impl;
#[cfg(test)]
mod tests;
pub use deposit::Deposit;
use deposit::{deserialize_deposit, serialize_deposit};

/// Storage key prefixes matching C# Notary contract.
const PREFIX_DEPOSIT: u8 = 1;
const PREFIX_MAX_NOT_VALID_BEFORE_DELTA: u8 = 10;

/// Default maximum NotValidBefore delta (20 rounds for 7 validators).
const DEFAULT_MAX_NOT_VALID_BEFORE_DELTA: u32 = 140;
/// Default expiration delta applied when deposit owner cannot override the lock height.
const DEFAULT_DEPOSIT_DELTA_TILL: u32 = 5760;
/// Minimum number of blocks ahead of the current height a deposit must remain locked.
const MIN_DEPOSIT_LEAD: u32 = 2;

/// The Notary native contract.
///
/// Activates with HF_Echidna hardfork.
#[derive(Debug)]
pub struct Notary {
    /// Contract ID (fixed at -10 per Neo protocol).
    id: i32,
    /// Contract script hash.
    hash: UInt160,
    /// Registered methods.
    methods: &'static [NativeMethod],
}

impl Notary {
    /// Contract ID for Notary (-10 per Neo protocol).
    const ID: i32 = -10;

    /// Creates a new Notary contract instance.
    ///
    /// Hash: `0xc1e14f19c3e60d0b9244d06dd7ba9b113135ec3b`, the official Neo N3
    /// Notary contract hash computed from
    /// `Helper.GetContractHash(UInt160.Zero, 0, "Notary")`.
    pub fn new() -> Self {
        super::stateless_native_contract!(Notary, "0xc1e14f19c3e60d0b9244d06dd7ba9b113135ec3b")
    }

    /// Gets storage key for a deposit.
    fn deposit_key(account: &UInt160) -> StorageKey {
        StorageKey::create_with_uint160(Self::ID, PREFIX_DEPOSIT, account)
    }

    /// Gets storage key for max not valid before delta.
    fn max_delta_key() -> StorageKey {
        StorageKey::create(Self::ID, PREFIX_MAX_NOT_VALID_BEFORE_DELTA)
    }

    fn parse_deposit_metadata(
        raw_item: Option<&StackItem>,
        data: Option<&Vec<u8>>,
        default_owner: &UInt160,
        allow_long_address: bool,
    ) -> Result<(UInt160, u32)> {
        let item = if let Some(item) = raw_item {
            item.clone()
        } else {
            let bytes = data.ok_or_else(|| {
                Error::native_contract("`data` parameter should be an array of 2 elements")
            })?;

            BinarySerializer::deserialize(bytes, &ExecutionEngineLimits::default(), None).map_err(
                |_| Error::native_contract("`data` parameter should be an array of 2 elements"),
            )?
        };

        let items = match item {
            StackItem::Array(array) => array.items(),
            StackItem::Struct(struct_item) => struct_item.items(),
            _ => {
                return Err(Error::native_contract(
                    "`data` parameter should be an array of 2 elements".to_string(),
                ));
            }
        };

        if items.len() != 2 {
            return Err(Error::native_contract(
                "`data` parameter should be an array of 2 elements".to_string(),
            ));
        }

        let owner = if items[0].is_null() {
            *default_owner
        } else {
            let bytes = items[0].as_bytes().map_err(|_| {
                Error::native_contract("Invalid deposit owner: cannot convert to bytes".to_string())
            })?;
            let valid_len = if allow_long_address {
                bytes.len() >= UInt160::LENGTH
            } else {
                bytes.len() == UInt160::LENGTH
            };
            if !valid_len {
                return Err(Error::native_contract(
                    "Deposit owner must be 20 bytes".to_string(),
                ));
            }
            UInt160::from_bytes(&bytes[..UInt160::LENGTH])
                .map_err(|_| Error::native_contract("Invalid deposit recipient"))?
        };

        let till_value = items[1]
            .as_int()
            .map_err(|err| Error::native_contract(format!("Invalid deposit expiration: {err}")))?;
        let till = till_value
            .to_u32()
            .ok_or_else(|| Error::native_contract("Deposit expiration must fit in u32"))?;

        Ok((owner, till))
    }

    /// Gets the GAS balance of an account (Arc version for engine calls).
    pub fn balance_of_arc(
        &self,
        snapshot: &Arc<PersistenceDataCache>,
        account: &UInt160,
    ) -> BigInt {
        self.balance_of(snapshot.as_ref(), account)
    }

    /// Gets the GAS balance of an account.
    pub fn balance_of(&self, snapshot: &PersistenceDataCache, account: &UInt160) -> BigInt {
        let key = Self::deposit_key(account);
        match snapshot.try_get(&key) {
            Some(item) => {
                let data = item.value_bytes();
                match deserialize_deposit(&data) {
                    Ok(deposit) => deposit.amount,
                    Err(_) => BigInt::zero(),
                }
            }
            None => BigInt::zero(),
        }
    }

    /// Gets the expiration block of an account's deposit (Arc version for engine calls).
    pub fn expiration_of_arc(
        &self,
        snapshot: &Arc<PersistenceDataCache>,
        account: &UInt160,
    ) -> u32 {
        self.expiration_of(snapshot.as_ref(), account)
    }

    /// Gets the expiration block of an account's deposit.
    pub fn expiration_of(&self, snapshot: &PersistenceDataCache, account: &UInt160) -> u32 {
        let key = Self::deposit_key(account);
        match snapshot.try_get(&key) {
            Some(item) => {
                let data = item.value_bytes();
                match deserialize_deposit(&data) {
                    Ok(deposit) => deposit.till,
                    Err(_) => 0,
                }
            }
            None => 0,
        }
    }

    /// Gets the maximum NotValidBefore delta (Arc version for engine calls).
    pub fn get_max_not_valid_before_delta_arc(&self, snapshot: &Arc<PersistenceDataCache>) -> u32 {
        self.get_max_not_valid_before_delta(snapshot.as_ref())
    }

    /// Gets the maximum NotValidBefore delta.
    pub fn get_max_not_valid_before_delta(&self, snapshot: &PersistenceDataCache) -> u32 {
        // C# parity: stored as variable-width signed-LE BigInteger bytes (StorageItem.Value),
        // not a fixed 4-byte u32. Empty bytes ⇒ 0; parse via BigInt::from_signed_bytes_le.
        let key = Self::max_delta_key();
        match snapshot.try_get(&key) {
            Some(item) => {
                let data = item.value_bytes();
                if data.is_empty() {
                    0
                } else {
                    BigInt::from_signed_bytes_le(&data)
                        .to_u32()
                        .unwrap_or(DEFAULT_MAX_NOT_VALID_BEFORE_DELTA)
                }
            }
            None => DEFAULT_MAX_NOT_VALID_BEFORE_DELTA,
        }
    }

    /// Sets deposit for an account.
    pub fn set_deposit(
        &self,
        snapshot: &PersistenceDataCache,
        account: &UInt160,
        deposit: &Deposit,
    ) {
        let key = Self::deposit_key(account);
        let data = serialize_deposit(deposit);
        snapshot.add(key, StorageItem::from_bytes(data));
    }

    fn persist_deposit(
        snapshot: &Arc<PersistenceDataCache>,
        key: StorageKey,
        existed: bool,
        deposit: &Deposit,
    ) {
        let data = StorageItem::from_bytes(serialize_deposit(deposit));
        if existed {
            snapshot.update(key, data);
        } else {
            snapshot.add(key, data);
        }
    }

    /// Handle NEP-17 GAS payment (deposit)
    fn on_nep17_payment(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.len() < 3 {
            return Err(Error::native_contract(
                "onNEP17Payment requires from, amount, and data arguments".to_string(),
            ));
        }
        let from = UInt160::from_bytes(&args[0])
            .map_err(|_| Error::native_contract("Invalid from address"))?;
        let amount = BigInt::from_signed_bytes_le(&args[1]);
        self.on_nep17_payment_typed(engine, from, amount, None, args.get(2))?;
        Ok(vec![1]) // true
    }

    pub(super) fn on_nep17_payment_typed(
        &self,
        engine: &mut ApplicationEngine,
        from: UInt160,
        amount: BigInt,
        raw_data: Option<&StackItem>,
        bytes_data: Option<&Vec<u8>>,
    ) -> Result<()> {
        // Verify caller is GAS contract
        let caller = engine.calling_script_hash();
        let gas_hash = crate::native::gas_token::GasToken::cached_hash();
        if caller != gas_hash {
            return Err(Error::native_contract(
                "onNEP17Payment can only be called by GAS contract".to_string(),
            ));
        }

        if amount.is_negative() {
            return Err(Error::native_contract(
                "Deposit amount cannot be negative".to_string(),
            ));
        }

        let snapshot = engine.snapshot_cache();
        let ledger = LedgerContract::new();
        let current_height = ledger
            .current_index(snapshot.as_ref())
            .unwrap_or_else(|_| NativeHelpers::current_index(engine.chain_queries().as_deref()));
        let allow_long_address = !engine.is_hardfork_enabled(Hardfork::HfHuyao);
        let (deposit_owner, mut till) =
            Self::parse_deposit_metadata(raw_data, bytes_data, &from, allow_long_address)?;

        let tx_sender = engine
            .script_container()
            .and_then(|container| container.as_any().downcast_ref::<Transaction>())
            .and_then(Transaction::sender)
            .ok_or_else(|| Error::native_contract("onNEP17Payment requires transaction context"))?;
        let allowed_change_till = tx_sender == deposit_owner;

        // C# Notary.OnNEP17Payment validates `till < currentHeight + 2` BEFORE loading deposit
        // or applying the `!allowedChangeTill` default override.
        if till < current_height.saturating_add(MIN_DEPOSIT_LEAD) {
            return Err(Error::native_contract(format!(
                "`till` shouldn't be less than the chain's height {} + 1",
                current_height.saturating_add(MIN_DEPOSIT_LEAD)
            )));
        }

        let key = Self::deposit_key(&deposit_owner);
        let (mut deposit, has_existing_deposit) = match snapshot.as_ref().try_get(&key) {
            Some(item) => (deserialize_deposit(&item.value_bytes())?, true),
            None => (Deposit::new(BigInt::zero(), 0), false),
        };

        if has_existing_deposit && till < deposit.till {
            return Err(Error::native_contract(format!(
                "`till` shouldn't be less than the previous value {}",
                deposit.till
            )));
        }

        if !has_existing_deposit {
            let policy = PolicyContract::new();
            let fee_per_key = policy
                .get_attribute_fee_for_type(
                    snapshot.as_ref(),
                    TransactionAttributeType::NotaryAssisted as u8,
                )
                .map_err(|err| {
                    Error::native_contract(format!("Failed to read Notary attribute fee: {err}"))
                })?;
            let min_required = BigInt::from(2) * BigInt::from(fee_per_key);
            if amount < min_required {
                return Err(Error::native_contract(format!(
                    "first deposit can not be less than {min_required}, got {amount}"
                )));
            }

            if !allowed_change_till {
                till = current_height.saturating_add(DEFAULT_DEPOSIT_DELTA_TILL);
            }
        } else if !allowed_change_till {
            till = deposit.till;
        }

        deposit.amount += amount;
        deposit.till = till;

        Self::persist_deposit(&snapshot, key, has_existing_deposit, &deposit);

        Ok(())
    }

    /// Lock deposit until specified block
    fn lock_deposit_until(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.len() < 2 {
            return Err(Error::native_contract(
                "lockDepositUntil requires account and till arguments".to_string(),
            ));
        }

        let account = UInt160::from_bytes(&args[0])
            .map_err(|_| Error::native_contract("Invalid account address"))?;
        let till_value = BigInt::from_signed_bytes_le(&args[1]);
        let till = till_value
            .to_u32()
            .ok_or_else(|| Error::native_contract("Invalid till argument"))?;
        self.lock_deposit_until_typed(engine, account, till)
            .map(|ok| vec![u8::from(ok)])
    }

    pub(super) fn lock_deposit_until_typed(
        &self,
        engine: &mut ApplicationEngine,
        account: UInt160,
        till: u32,
    ) -> Result<bool> {
        // Verify witness for account
        if !engine.check_witness_hash(&account)? {
            return Ok(false);
        }

        let snapshot = engine.snapshot_cache();
        let ledger = LedgerContract::new();
        let current_height = ledger
            .current_index(snapshot.as_ref())
            .unwrap_or_else(|_| NativeHelpers::current_index(engine.chain_queries().as_deref()));
        if till < current_height.saturating_add(MIN_DEPOSIT_LEAD) {
            return Ok(false);
        }

        let key = Self::deposit_key(&account);
        let Some(item) = snapshot.as_ref().try_get(&key) else {
            return Ok(false);
        };
        let current_deposit = deserialize_deposit(&item.value_bytes())?;

        // Can only extend or keep existing lock height; cannot reduce (`till < deposit.till`).
        if till < current_deposit.till {
            return Ok(false);
        }

        let new_deposit = Deposit::new(current_deposit.amount, till);
        Self::persist_deposit(&snapshot, key, true, &new_deposit);

        Ok(true)
    }

    /// Withdraw deposit after expiration
    #[cfg(test)]
    fn withdraw(&self, engine: &mut ApplicationEngine, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        self.withdraw_with_vm(engine, None, args)
    }

    fn withdraw_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.len() < 2 {
            return Err(Error::native_contract(
                "withdraw requires from and to arguments".to_string(),
            ));
        }

        // Direct Rust `invoke` callers pass empty / `[0x00]` as null sentinels;
        // `CallNative` enters via `try_invoke_stack_items_with_vm` with exact `StackItem::Null`.
        let to_bytes = (!args[1].is_empty() && args[1] != [0x00]).then_some(args[1].as_slice());
        Ok(vec![u8::from(
            self.withdraw_with_vm_typed(engine, vm, &args[0], to_bytes)?,
        )])
    }

    pub(super) fn withdraw_with_vm_typed(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        from_bytes: &[u8],
        to_bytes: Option<&[u8]>,
    ) -> Result<bool> {
        let from = UInt160::from_bytes(from_bytes)
            .map_err(|_| Error::native_contract("Invalid from address"))?;
        let to = match to_bytes {
            None => from,
            Some(bytes) => UInt160::from_bytes(bytes)
                .map_err(|_| Error::native_contract("Invalid to address"))?,
        };

        // Verify witness for from account
        if !engine.check_witness_hash(&from)? {
            return Ok(false);
        }

        let snapshot = engine.snapshot_cache();
        let key = Self::deposit_key(&from);

        let Some(item) = snapshot.as_ref().try_get(&key) else {
            return Ok(false);
        };
        let deposit = deserialize_deposit(&item.value_bytes())?;

        // Check if deposit has expired
        let ledger = LedgerContract::new();
        let current_height = ledger
            .current_index(snapshot.as_ref())
            .unwrap_or_else(|_| NativeHelpers::current_index(engine.chain_queries().as_deref()));
        if deposit.till > current_height {
            return Ok(false);
        }

        // Delete deposit
        snapshot.delete(&key);

        // Invoke GAS.transfer via CallFromNativeContractAsync parity (C# Notary.cs:246),
        // billing full GAS.transfer native/VM fees and routing through caller context.
        let contract_hash = self.hash();
        let gas_hash = GasToken::new().hash();
        let transferred = if engine.invocation_stack_depth() == 0 {
            GasToken::new().transfer_internal(
                engine,
                &contract_hash,
                &to,
                &deposit.amount,
                StackItem::null(),
                true,
            )?
        } else {
            let transfer_args = vec![
                StackItem::from_byte_string(contract_hash.as_byte_slice().as_slice()),
                StackItem::from_byte_string(to.as_byte_slice().as_slice()),
                StackItem::from_int(deposit.amount.clone()),
                StackItem::null(),
            ];
            let (state, result_item) = match vm {
                Some(vm) => {
                    let original_depth = vm.invocation_stack().len();
                    engine.call_from_native_contract_dynamic_with_vm(
                        vm,
                        &contract_hash,
                        &gas_hash,
                        "transfer",
                        true,
                        transfer_args,
                    )?;
                    let state =
                        engine.execute_until_invocation_stack_depth_with_vm(vm, original_depth);
                    let item = if state == neo_vm::VmState::FAULT {
                        None
                    } else {
                        Some(
                            vm.pop()
                                .map_err(|e| Error::invalid_operation(e.to_string()))?,
                        )
                    };
                    (state, item)
                }
                None => {
                    let original_depth = engine.invocation_stack().len();
                    engine.call_from_native_contract_dynamic(
                        &contract_hash,
                        &gas_hash,
                        "transfer",
                        true,
                        transfer_args,
                    )?;
                    let state = engine.execute_until_invocation_stack_depth(original_depth);
                    let item = if state == neo_vm::VmState::FAULT {
                        None
                    } else {
                        Some(engine.pop().map_err(Error::invalid_operation)?)
                    };
                    (state, item)
                }
            };
            if state == neo_vm::VmState::FAULT {
                let message = engine.fault_exception().map_or_else(
                    || "VM execution faulted during GAS.transfer".to_string(),
                    ToString::to_string,
                );
                return Err(Error::invalid_operation(message));
            }
            result_item
                .ok_or_else(|| Error::invalid_operation("Missing GAS.transfer return value"))?
                .as_bool()
                .map_err(|e| Error::invalid_operation(e.to_string()))?
        };
        if !transferred {
            return Err(Error::native_contract(format!(
                "Transfer to {to} has failed"
            )));
        }

        Ok(true) // true
    }

    /// Set maximum NotValidBefore delta (committee only)
    fn set_max_not_valid_before_delta(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.is_empty() {
            return Err(Error::native_contract(
                "setMaxNotValidBeforeDelta requires value argument".to_string(),
            ));
        }

        let value = BigInt::from_signed_bytes_le(&args[0])
            .to_u32()
            .ok_or_else(|| {
                Error::native_contract(
                    "setMaxNotValidBeforeDelta requires value argument".to_string(),
                )
            })?;
        self.set_max_not_valid_before_delta_typed(engine, value)?;
        Ok(vec![])
    }

    pub(super) fn set_max_not_valid_before_delta_typed(
        &self,
        engine: &mut ApplicationEngine,
        value: u32,
    ) -> Result<()> {
        if value == 0 {
            return Err(Error::native_contract(
                "Max delta must be positive".to_string(),
            ));
        }

        let snapshot = engine.snapshot_cache();
        let policy = PolicyContract::new();
        let max_valid_increment = policy
            .get_max_valid_until_block_increment_snapshot(
                snapshot.as_ref(),
                engine.protocol_settings(),
            )
            .map_err(|err| {
                Error::native_contract(format!(
                    "Failed to read MaxValidUntilBlock increment: {err}"
                ))
            })?;
        let min_allowed =
            u32::try_from(engine.protocol_settings().validators_count.max(0)).unwrap_or(0);
        let max_allowed = max_valid_increment.saturating_div(2);

        if value < min_allowed || value > max_allowed {
            return Err(Error::native_contract(format!(
                "MaxNotValidBeforeDelta cannot be more than {max_allowed} or less than {min_allowed}"
            )));
        }

        NativeHelpers::require_committee_witness(engine, "setMaxNotValidBeforeDelta")?;

        let key = Self::max_delta_key();
        let value_bytes = crate::native::helpers::encode_u64_signed_le(u64::from(value));
        if snapshot.as_ref().try_get(&key).is_some() {
            snapshot.update(key, StorageItem::from_bytes(value_bytes));
        } else {
            snapshot.add(key, StorageItem::from_bytes(value_bytes));
        }

        Ok(())
    }

    fn verify(&self, engine: &mut ApplicationEngine, args: &[Vec<u8>]) -> Result<Vec<u8>> {
        if args.is_empty() {
            return Err(Error::native_contract(
                "verify requires signature argument".to_string(),
            ));
        }
        self.verify_bytes(engine, &args[0])
            .map(|ok| vec![u8::from(ok)])
    }

    pub(super) fn verify_bytes(
        &self,
        engine: &mut ApplicationEngine,
        signature: &[u8],
    ) -> Result<bool> {
        if signature.len() != 64 {
            return Ok(false);
        }

        let Some(tx) = engine
            .script_container()
            .and_then(|container| container.as_any().downcast_ref::<Transaction>())
        else {
            return Ok(false);
        };

        if tx
            .get_attribute(TransactionAttributeType::NotaryAssisted)
            .is_none()
        {
            return Ok(false);
        }

        for signer in tx.signers() {
            if signer.account == self.hash() {
                if signer.scopes != WitnessScope::NONE {
                    return Ok(false);
                }
                break;
            }
        }

        if tx.sender() == Some(self.hash()) {
            if tx.signers().len() != 2 {
                return Ok(false);
            }
            let payer = tx.signers()[1].account;
            let snapshot = engine.snapshot_cache();
            let deposit = snapshot
                .as_ref()
                .try_get(&Self::deposit_key(&payer))
                .and_then(|item| deserialize_deposit(&item.value_bytes()).ok());
            let Some(deposit) = deposit else {
                return Ok(false);
            };
            let total_fee = BigInt::from(tx.system_fee()) + BigInt::from(tx.network_fee());
            if deposit.amount < total_fee {
                return Ok(false);
            }
        } else if !tx
            .get_attributes(TransactionAttributeType::Conflicts)
            .is_empty()
        {
            return Ok(false);
        }

        let snapshot = engine.snapshot_cache();
        let ledger = LedgerContract::new();
        let current_height = ledger
            .current_index(snapshot.as_ref())
            .unwrap_or_else(|_| NativeHelpers::current_index(engine.chain_queries().as_deref()));
        let notaries = RoleManagement::new()
            .get_designated_by_role_at(snapshot.as_ref(), Role::P2PNotary, current_height + 1)
            .map_err(|err| Error::native_contract(format!("Failed to read notary nodes: {err}")))?;
        let sign_data = neo_protocol::get_sign_data_vec(tx, engine.protocol_settings().network)
            .map_err(|err| Error::native_contract(format!("Failed to compute sign data: {err}")))?;

        let valid = notaries.iter().any(|notary| {
            Crypto::verify_signature_secp256r1(&sign_data, signature, notary.as_bytes())
        });

        Ok(valid)
    }

    /// Reads the designated P2P notary nodes for the height after the current one.
    ///
    /// `queries` is the explicit [`NativeChainQueries`] carrier supplied by the
    /// real caller; it is only consulted when the `LedgerContract` snapshot read
    /// fails, and a missing provider keeps the index `0` fallback.
    fn get_notary_nodes(
        &self,
        snapshot: &PersistenceDataCache,
        queries: Option<&dyn NativeChainQueries>,
    ) -> Result<Vec<neo_cryptography::ECPoint>> {
        let ledger = LedgerContract::new();
        let current_height = ledger
            .current_index(snapshot)
            .unwrap_or_else(|_| NativeHelpers::current_index(queries));
        RoleManagement::new().get_designated_by_role_at(
            snapshot,
            Role::P2PNotary,
            current_height + 1,
        )
    }
}
