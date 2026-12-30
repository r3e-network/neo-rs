//! GAS native token (NEP-17).
//!
//! Migrated from `neo-core/src/smart_contract/native/gas_token/mod.rs`.
//!
//! Import adaptation applied per task-120 mapping (`crate::*` → concrete
//! destination crates; `crate::smart_contract::native::*` → `crate::native::*`;
//! `crate::impl_default_via_new!` → `neo_storage::impl_default_via_new!`;
//! `crate::smart_contract::native::static_native_methods!` →
//! `crate::native::static_native_methods!`). Sibling `super::*` references are
//! preserved because the module nesting under `native/` is unchanged.

use super::AccountState;
use super::fungible_token::{FungibleToken, PREFIX_ACCOUNT as ACCOUNT_PREFIX, PREFIX_TOTAL_SUPPLY};
use super::native_contract::{NativeContract, NativeMethod};
use super::policy_contract::PolicyContract;
use super::security_fixes::{PermissionValidator, SafeArithmetic};
use crate::application_engine::ApplicationEngine;
use crate::error::{CoreError, CoreResult};
use crate::helper::Helper;
use crate::native::helpers::{encode_bigint, serialize_stack_value_native};
use crate::storage_context::StorageContext;
use crate::storage_item::StorageItemExt;
use neo_primitives::UInt160;
use neo_protocol::payloads::{Transaction, TransactionAttribute, TransactionAttributeType};
use neo_storage::StorageItem;
use neo_storage::StorageKey;
use neo_storage::persistence::read_only_store::ReadOnlyStoreGeneric;
use neo_vm::StackItem;
use neo_vm::StackValue;
use neo_vm::binary_serializer::BinarySerializer;
use num_bigint::BigInt;
use num_traits::{Signed, ToPrimitive, Zero};
use std::sync::LazyLock;

static GAS_HASH: LazyLock<UInt160> =
    LazyLock::new(|| Helper::get_contract_hash(&UInt160::zero(), 0, "GasToken"));

impl GasToken {
    /// Returns the cached `GasToken` contract hash without recomputing SHA-256/RIPEMD-160.
    #[inline]
    pub(crate) fn cached_hash() -> UInt160 {
        *GAS_HASH
    }
}

/// Emits a watched-account trace entry with the fields every GAS watch carries
/// (block, trigger, transaction), followed by the event-specific `fields`.
macro_rules! watched_event {
    ($engine:expr, $($field:tt)*) => {
        tracing::info!(
            target: "neo",
            block_index = $engine.current_block_index(),
            trigger = ?$engine.trigger(),
            tx_hash = %Self::watched_tx_hash($engine),
            $($field)*
        )
    };
}
/// Traces the mint or burn of `amount` for a watched `account`, with its balance before the change.
macro_rules! watched_supply_change {
    ($engine:expr, $account:expr, $amount:expr, $balance:expr, $message:literal) => {
        if Self::is_watched_account($account) {
            watched_event!(
                $engine,
                account = %$account,
                amount = %$amount,
                balance_before = %$balance,
                $message
            )
        }
    };
}

/// GAS native token with NEP-17 compliant behaviour.
#[derive(Debug)]
pub struct GasToken {
    methods: &'static [NativeMethod],
}

neo_storage::impl_default_via_new!(GasToken);

impl GasToken {
    /// Native contract identifier for GasToken (-6).
    pub const ID: i32 = -6;
    const SYMBOL: &'static str = "GAS";
    const DECIMALS: u8 = 8;
    const NAME: &'static str = "GasToken";

    /// Returns the well-known script hash of the GasToken native contract.
    #[inline]
    pub fn contract_hash() -> UInt160 {
        *GAS_HASH
    }

    /// Creates a new GasToken native contract instance.
    pub fn new() -> Self {
        Self {
            methods: crate::native::static_native_methods!(GasToken::native_methods()),
        }
    }

    /// Returns the GAS token symbol (`"GAS"`).
    pub fn symbol(&self) -> &'static str {
        Self::SYMBOL
    }

    /// Returns the number of decimal places used by GAS (8).
    pub fn decimals(&self) -> u8 {
        Self::DECIMALS
    }

    fn invoke_method(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        if let Some(result) = self.ft_invoke_standard_read(engine, method, args) {
            return result;
        }

        match method {
            "transfer" => self.transfer(engine, args),
            _ => Err(CoreError::native_contract(format!(
                "Unknown method: {method}"
            ))),
        }
    }

    fn transfer(&self, engine: &mut ApplicationEngine, args: &[Vec<u8>]) -> CoreResult<Vec<u8>> {
        let (from, to, amount, data_item) =
            Self::ft_parse_transfer_args(args, "transfer expects from, to, amount, data")?;
        let transferred = self.transfer_typed(engine, from, to, amount, data_item)?;
        Ok(vec![u8::from(transferred)])
    }

    pub(super) fn transfer_typed(
        &self,
        engine: &mut ApplicationEngine,
        from: UInt160,
        to: UInt160,
        amount: BigInt,
        data_item: StackItem,
    ) -> CoreResult<bool> {
        PermissionValidator::validate_non_negative(&amount, "Transfer amount")?;

        // C# parity: FungibleToken.Transfer uses engine.CallingScriptHash, NOT
        // CurrentScriptHash. CallingScriptHash is None when there is no calling
        // script (which never equals any UInt160, including UInt160::zero()).
        let caller = engine.get_calling_script_hash();
        let watched_from = Self::is_watched_account(&from);
        let watched_to = Self::is_watched_account(&to);
        let from_matches_caller = caller == Some(from);
        let witness_verified = if from_matches_caller {
            true
        } else {
            engine.check_witness_hash(&from)?
        };

        let caller_hash = caller.unwrap_or_else(UInt160::zero);
        if watched_from || watched_to {
            watched_event!(
                engine,
                from = %from,
                to = %to,
                caller = %caller_hash,
                amount = %amount,
                from_matches_caller,
                witness_verified,
                "watched GAS transfer authorization"
            );
        }

        if !witness_verified {
            if watched_from || watched_to {
                watched_event!(
                    engine,
                    from = %from,
                    to = %to,
                    caller = %caller_hash,
                    amount = %amount,
                    "watched GAS transfer rejected by witness check"
                );
            }
            return Ok(false);
        }

        self.transfer_internal_authorized(engine, &from, &to, &amount, data_item, true)
    }

    /// Internal GAS transfer used by native contracts (e.g. `Notary::withdraw`)
    /// without going through `engine.call_native_contract` or re-billing external
    /// `GasToken.transfer` CPU and storage fees.
    pub(crate) fn transfer_internal(
        &self,
        engine: &mut ApplicationEngine,
        from: &UInt160,
        to: &UInt160,
        amount: &BigInt,
        data_item: StackItem,
        call_on_payment: bool,
    ) -> CoreResult<bool> {
        PermissionValidator::validate_non_negative(amount, "Transfer amount")?;
        self.transfer_internal_authorized(engine, from, to, amount, data_item, call_on_payment)
    }

    fn transfer_internal_authorized(
        &self,
        engine: &mut ApplicationEngine,
        from: &UInt160,
        to: &UInt160,
        amount: &BigInt,
        data_item: StackItem,
        call_on_payment: bool,
    ) -> CoreResult<bool> {
        let watched_from = Self::is_watched_account(from);
        let watched_to = Self::is_watched_account(to);
        let caller = engine.calling_script_hash();

        if amount.is_zero() {
            // Match Neo C# `FungibleToken.Transfer`: reads `keyFrom` (never `keyTo`) even on zero-amount transfers.
            if engine.snapshot_cache().is_observing_reads() {
                let _ = engine.snapshot_cache().try_get(&Self::account_key(from));
            }
            self.ft_emit_transfer(engine, Some(from), Some(to), amount)?;
            if call_on_payment {
                self.ft_queue_nep17_payment(engine, to, Some(from), amount, data_item)?;
            }
            return Ok(true);
        }

        // Fast path: non-watched transfers whose amount and balances fit in a
        // non-negative `i128` avoid BigInt decode/encode allocations. Any
        // out-of-range value or arithmetic overflow falls through to the
        // canonical BigInt path below.
        if !watched_from
            && !watched_to
            && let Some(amount_i128) = amount.to_i128().filter(|&a| a > 0)
        {
            let snapshot = engine.snapshot_cache();
            let snapshot_ref = snapshot.as_ref();
            let from_key = Self::account_key(from);
            // Missing key is zero. Present empty/undecodable bytes are a fast-path
            // miss so the canonical path can fail closed via `balance_of_snapshot`.
            if let Some((from_balance_i128, true)) = match snapshot_ref
                .with_value_bytes(&from_key, Self::decode_account_balance_i128_fast)
            {
                Some(val) => val.filter(|&v| v >= 0).map(|v| (v, true)),
                None => Some((0, false)),
            } {
                if from_balance_i128 < amount_i128 {
                    return Ok(false);
                }
                if from == to {
                    drop(snapshot);
                    self.ft_emit_transfer(engine, Some(from), Some(to), amount)?;
                    if call_on_payment {
                        self.ft_queue_nep17_payment(engine, to, Some(from), amount, data_item)?;
                    }
                    return Ok(true);
                }
                let to_key = Self::account_key(to);
                if let Some(new_from_i128) = from_balance_i128.checked_sub(amount_i128)
                    && let Some((to_balance_i128, to_existed)) = match snapshot_ref
                        .with_value_bytes(&to_key, Self::decode_account_balance_i128_fast)
                    {
                        Some(val) => val.filter(|&v| v >= 0).map(|v| (v, true)),
                        None => Some((0, false)),
                    }
                    && let Some(new_to_i128) = to_balance_i128.checked_add(amount_i128)
                {
                    drop(snapshot);
                    let context = StorageContext {
                        id: Self::ID,
                        is_read_only: false,
                    };
                    let (to_buf, to_len) = Self::encode_account_state_i128_fast(new_to_i128);
                    if new_from_i128 == 0 {
                        let mut from_suffix = [0u8; 1 + neo_primitives::UINT160_SIZE];
                        from_suffix[0] = ACCOUNT_PREFIX;
                        from_suffix[1..].copy_from_slice(&from.as_bytes());
                        engine.delete_storage_item(&context, &from_suffix)?;
                        engine.put_native_storage_item_with_hint(
                            &context,
                            to_key,
                            StorageItem::from_slice(&to_buf[..to_len]),
                            to_existed,
                        )?;
                    } else {
                        let (from_buf, from_len) =
                            Self::encode_account_state_i128_fast(new_from_i128);
                        engine.put_native_storage_items_batch_with_hints_array(
                            &context,
                            [
                                (
                                    from_key,
                                    StorageItem::from_slice(&from_buf[..from_len]),
                                    true,
                                ),
                                (
                                    to_key,
                                    StorageItem::from_slice(&to_buf[..to_len]),
                                    to_existed,
                                ),
                            ],
                        )?;
                    }
                    self.ft_emit_transfer(engine, Some(from), Some(to), amount)?;
                    if call_on_payment {
                        self.ft_queue_nep17_payment(engine, to, Some(from), amount, data_item)?;
                    }
                    return Ok(true);
                }
            } else if snapshot_ref.try_get(&from_key).is_none() {
                return Ok(false);
            }
        }

        let snapshot = engine.snapshot_cache();
        let snapshot_ref = snapshot.as_ref();
        let from_balance = self.balance_of_snapshot(snapshot_ref, from)?;

        // Validate balance is sufficient
        if from_balance < *amount {
            if watched_from || watched_to {
                watched_event!(
                    engine,
                    from = %from,
                    to = %to,
                    caller = %caller,
                    amount = %amount,
                    from_balance = %from_balance,
                    "watched GAS transfer rejected by insufficient balance"
                );
            }
            return Ok(false);
        }

        // Use safe arithmetic for balance updates
        let new_from_balance = SafeArithmetic::safe_sub(&from_balance, amount)?;
        let to_balance = self.balance_of_snapshot(snapshot_ref, to)?;
        let new_to_balance = SafeArithmetic::safe_add(&to_balance, amount)?;

        if from == to {
            self.ft_emit_transfer(engine, Some(from), Some(to), amount)?;
            if call_on_payment {
                self.ft_queue_nep17_payment(engine, to, Some(from), amount, data_item)?;
            }
            return Ok(true);
        }

        let context = engine.get_native_storage_context(&self.hash())?;
        self.write_account_balance(&context, engine, from, &new_from_balance)?;
        self.write_account_balance(&context, engine, to, &new_to_balance)?;
        self.ft_emit_transfer(engine, Some(from), Some(to), amount)?;

        if call_on_payment {
            self.ft_queue_nep17_payment(engine, to, Some(from), amount, data_item)?;
        }

        if watched_from || watched_to {
            watched_event!(
                engine,
                from = %from,
                to = %to,
                caller = %caller,
                amount = %amount,
                from_balance_before = %from_balance,
                from_balance_after = %new_from_balance,
                to_balance_before = %to_balance,
                to_balance_after = %new_to_balance,
                "watched GAS transfer applied"
            );
        }

        Ok(true)
    }

    fn total_supply_key() -> StorageKey {
        StorageKey::create(Self::ID, PREFIX_TOTAL_SUPPLY)
    }

    #[inline]
    fn total_supply_suffix() -> [u8; 1] {
        [PREFIX_TOTAL_SUPPLY]
    }

    #[inline]
    fn account_suffix(account: &UInt160) -> [u8; 1 + neo_primitives::UINT160_SIZE] {
        let mut suffix = [0u8; 1 + neo_primitives::UINT160_SIZE];
        suffix[0] = ACCOUNT_PREFIX;
        suffix[1..].copy_from_slice(&account.as_bytes());
        suffix
    }

    fn encode_account_state_fast(balance: &BigInt) -> Option<([u8; 40], usize)> {
        let mut buf = [0u8; 40];
        buf[0] = neo_vm::StackItemType::Struct.to_byte();
        buf[1] = 1;
        buf[2] = neo_vm::StackItemType::Integer.to_byte();
        if balance.is_zero() {
            buf[3] = 0;
            return Some((buf, 4));
        }
        if let Some(value) = balance.to_i128() {
            let (le, le_len) = Self::encode_i128_signed_le(value);
            buf[3] = le_len as u8;
            let len = 4 + le_len;
            buf[4..len].copy_from_slice(&le[..le_len]);
            return Some((buf, len));
        }
        let le = balance.to_signed_bytes_le();
        if le.len() > 32 {
            return None;
        }
        buf[3] = le.len() as u8;
        let len = 4 + le.len();
        buf[4..len].copy_from_slice(&le);
        Some((buf, len))
    }

    /// Encodes a signed `i128` in minimal little-endian two's-complement format (`0 => []`).
    #[inline]
    pub fn encode_i128_signed_le(value: i128) -> ([u8; 16], usize) {
        if value == 0 {
            return ([0u8; 16], 0);
        }
        let bytes = value.to_le_bytes();
        let mut len = 16usize;
        if value > 0 {
            while len > 1 && bytes[len - 1] == 0 && (bytes[len - 2] & 0x80) == 0 {
                len -= 1;
            }
        } else {
            while len > 1 && bytes[len - 1] == 0xFF && (bytes[len - 2] & 0x80) != 0 {
                len -= 1;
            }
        }
        (bytes, len)
    }

    /// Encodes an `AccountState` with `i128` balance into a stack buffer matching `BinarySerializer`.
    #[inline]
    pub fn encode_account_state_i128_fast(balance: i128) -> ([u8; 20], usize) {
        let mut buf = [0u8; 20];
        buf[0] = neo_vm::StackItemType::Struct.to_byte();
        buf[1] = 1;
        buf[2] = neo_vm::StackItemType::Integer.to_byte();
        let (le, le_len) = Self::encode_i128_signed_le(balance);
        buf[3] = le_len as u8;
        let len = 4 + le_len;
        buf[4..len].copy_from_slice(&le[..le_len]);
        (buf, len)
    }

    /// Decodes a canonical `BigInteger` signed little-endian byte slice into `i128`.
    #[inline]
    pub fn decode_i128_signed_le(bytes: &[u8]) -> Option<i128> {
        if bytes.is_empty() {
            return Some(0);
        }
        let len = bytes.len();
        if len > 16 {
            return None;
        }
        let fill = if bytes[len - 1] & 0x80 != 0 {
            0xFF
        } else {
            0x00
        };
        let mut ext = [fill; 16];
        ext[..len].copy_from_slice(bytes);
        Some(i128::from_le_bytes(ext))
    }

    /// Fast zero-allocation decoder for canonical `AccountState` GAS balances (`i128`).
    ///
    /// Present empty or non-canonical bytes return `None`. Callers must distinguish a
    /// missing storage key (zero balance) from a present empty row (corrupt; fail closed).
    #[inline]
    pub fn decode_account_balance_i128_fast(bytes: &[u8]) -> Option<i128> {
        if bytes.len() < 4
            || bytes[0] != neo_vm::StackItemType::Struct.to_byte()
            || bytes[1] != 1
            || bytes[2] != neo_vm::StackItemType::Integer.to_byte()
        {
            return None;
        }
        let int_len = bytes[3] as usize;
        if int_len > 16 || bytes.len() != 4 + int_len {
            return None;
        }
        Self::decode_i128_signed_le(&bytes[4..])
    }

    /// Returns `true` if `NEO_GAS_WATCH_ACCOUNT` is active.
    pub fn has_watched_account() -> bool {
        Self::watched_account().is_some()
    }

    /// Reads an account's non-negative GAS balance as `i128` when it fits.
    ///
    /// Returns `None` when the balance does not fit, is negative, or the present
    /// account storage is corrupt (fast paths treat that as unavailable).
    pub fn balance_of_i128_snapshot<S>(&self, snapshot: &S, account: &UInt160) -> Option<i128>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        self.balance_of_snapshot(snapshot, account)
            .ok()?
            .to_i128()
            .filter(|&v| v >= 0)
    }

    /// Reads GAS `totalSupply` as non-negative `i128` when it fits.
    pub fn total_supply_i128_snapshot<S>(&self, snapshot: &S) -> Option<i128>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        self.total_supply_snapshot(snapshot)
            .to_i128()
            .filter(|&v| v >= 0)
    }

    /// Returns the `StorageKey` for a `GasToken` account balance.
    pub fn account_key(account: &UInt160) -> StorageKey {
        StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, account)
    }

    /// Reads an account's non-negative GAS balance together with whether a backing row existed.
    pub fn balance_with_presence_i128_snapshot<S>(
        &self,
        snapshot: &S,
        account: &UInt160,
    ) -> Option<(i128, bool)>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        match snapshot.try_get(&Self::account_key(account)) {
            Some(item) => Self::decode_account_balance_i128_fast(item.value_bytes().as_ref())
                .map(|balance| (balance, true)),
            None => Some((0, false)),
        }
    }

    /// Encodes the raw 25-byte serialized storage key (`id_le || ACCOUNT_PREFIX || account`)
    /// for a GAS account balance without heap allocation.
    #[inline]
    pub fn raw_account_key(account: &UInt160) -> [u8; 4 + 1 + neo_primitives::UINT160_SIZE] {
        let mut raw = [0u8; 4 + 1 + neo_primitives::UINT160_SIZE];
        raw[..4].copy_from_slice(&Self::ID.to_le_bytes());
        raw[4] = ACCOUNT_PREFIX;
        raw[5..].copy_from_slice(&account.as_bytes());
        raw
    }

    /// Encodes the raw 5-byte serialized storage key (`id_le || PREFIX_TOTAL_SUPPLY`)
    /// for GAS `totalSupply` without heap allocation.
    #[inline]
    pub const fn raw_total_supply_key() -> [u8; 5] {
        let id = Self::ID.to_le_bytes();
        [id[0], id[1], id[2], id[3], PREFIX_TOTAL_SUPPLY]
    }

    /// Encodes a single `GasToken` account balance `(StorageKey, StorageItem)` pair.
    pub fn encode_account_entry_i128(
        account: &UInt160,
        balance: i128,
    ) -> (StorageKey, StorageItem) {
        let (buf, len) = Self::encode_account_state_i128_fast(balance);
        (
            Self::account_key(account),
            StorageItem::from_bytes(buf[..len].to_vec()),
        )
    }

    /// Encodes the `GasToken` `totalSupply` `(StorageKey, StorageItem)` pair.
    pub fn encode_total_supply_entry_i128(supply: i128) -> (StorageKey, StorageItem) {
        let (buf, len) = Self::encode_i128_signed_le(supply);
        (
            Self::total_supply_key(),
            StorageItem::from_bytes(buf[..len].to_vec()),
        )
    }

    /// Fast direct-snapshot GAS committee reward mint without creating an `ApplicationEngine`.
    ///
    /// Returns `Ok(false)` without mutating storage if overflow or negative balance occurs,
    /// allowing the caller to fall back to the full canonical `ApplicationEngine` path.
    pub fn mint_reward_fast_snapshot(
        &self,
        snapshot: &neo_storage::persistence::PersistenceDataCache,
        account: &UInt160,
        reward: i128,
        cached_balance: &mut Option<i128>,
        cached_total_supply: &mut Option<i128>,
    ) -> CoreResult<bool> {
        if Self::has_watched_account() || reward < 0 {
            return Ok(false);
        }
        if reward == 0 {
            return Ok(true);
        }
        let balance = match *cached_balance {
            Some(v) => v,
            None => match self.balance_of_snapshot(snapshot, account)?.to_i128() {
                Some(v) if v >= 0 => v,
                _ => return Ok(false),
            },
        };
        let Some(new_balance) = balance.checked_add(reward) else {
            return Ok(false);
        };
        let supply = match *cached_total_supply {
            Some(v) => v,
            None => match self.total_supply_snapshot(snapshot).to_i128() {
                Some(v) if v >= 0 => v,
                _ => return Ok(false),
            },
        };
        let Some(new_supply) = supply.checked_add(reward) else {
            return Ok(false);
        };

        let (account_buf, account_len) = Self::encode_account_state_i128_fast(new_balance);
        let account_key = StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, account);
        snapshot.update(
            account_key,
            StorageItem::from_bytes(account_buf[..account_len].to_vec()),
        );

        let (supply_buf, supply_len) = Self::encode_i128_signed_le(new_supply);
        snapshot.update(
            Self::total_supply_key(),
            StorageItem::from_bytes(supply_buf[..supply_len].to_vec()),
        );

        *cached_balance = Some(new_balance);
        *cached_total_supply = Some(new_supply);
        Ok(true)
    }

    fn decode_account_state_fast(bytes: &[u8]) -> Option<AccountState> {
        if bytes.len() < 4
            || bytes[0] != neo_vm::StackItemType::Struct.to_byte()
            || bytes[1] != 1
            || bytes[2] != neo_vm::StackItemType::Integer.to_byte()
        {
            return None;
        }
        let int_len = bytes[3] as usize;
        if int_len > 32 || bytes.len() != 4 + int_len {
            return None;
        }
        Some(AccountState::with_balance(BigInt::from_signed_bytes_le(
            &bytes[4..],
        )))
    }

    /// Decodes a present account storage item as C# `GetInteroperable<AccountState>`.
    ///
    /// Missing keys are handled by callers as zero balance. Present but empty or
    /// non-canonical bytes must fail closed — never silent zero / raw bigint.
    fn account_state_from_item(item: &StorageItem) -> CoreResult<AccountState> {
        let bytes = item.value_bytes();
        if bytes.is_empty() {
            return Err(CoreError::native_contract(
                "Invalid AccountState storage".to_string(),
            ));
        }
        if let Some(state) = Self::decode_account_state_fast(bytes.as_ref()) {
            return Ok(state);
        }

        let stack_value = BinarySerializer::deserialize_stack_value(bytes.as_ref())
            .map_err(|e| CoreError::native_contract(format!("Invalid AccountState: {e}")))?;
        let StackValue::Struct(_) = &stack_value else {
            return Err(CoreError::native_contract(
                "Invalid AccountState storage".to_string(),
            ));
        };
        let mut state = AccountState::default();
        state.from_stack_value(stack_value)?;
        Ok(state)
    }

    fn notary_fee_deduction(
        policy: &PolicyContract,
        snapshot: &neo_storage::persistence::PersistenceDataCache,
        tx: &Transaction,
    ) -> CoreResult<i64> {
        let Some(TransactionAttribute::NotaryAssisted(attr)) = tx
            .attributes()
            .iter()
            .find(|attribute| matches!(attribute, TransactionAttribute::NotaryAssisted(_)))
        else {
            return Ok(0);
        };

        let fee_per_key = policy
            .get_attribute_fee_for_type(snapshot, TransactionAttributeType::NotaryAssisted as u8)?;
        let nkeys = i64::from(attr.nkeys);
        nkeys
            .checked_add(1)
            .and_then(|n| n.checked_mul(fee_per_key))
            .ok_or_else(|| CoreError::native_contract("Notary fee calculation overflow"))
    }

    fn watched_account() -> Option<&'static UInt160> {
        crate::env_flags::gas_watch_account()
    }

    fn is_watched_account(account: &UInt160) -> bool {
        Self::watched_account().is_some_and(|watched| watched == account)
    }

    fn watched_tx_hash(engine: &ApplicationEngine) -> String {
        engine
            .script_container()
            .and_then(|container| container.hash().ok())
            .map_or_else(|| "<none>".to_string(), |hash| hash.to_string())
    }

    fn write_account_balance(
        &self,
        context: &StorageContext,
        engine: &mut ApplicationEngine,
        account: &UInt160,
        balance: &BigInt,
    ) -> CoreResult<()> {
        let watched = Self::is_watched_account(account);
        let previous_balance = if watched {
            let snapshot = engine.snapshot_cache();
            self.balance_of_snapshot(snapshot.as_ref(), account)?
        } else {
            BigInt::zero()
        };
        let key = Self::account_suffix(account);
        let op = if balance.is_zero() {
            engine.delete_storage_item(context, &key)?;
            "delete"
        } else {
            if let Some((buf, len)) = Self::encode_account_state_fast(balance) {
                engine.put_storage_item(context, &key, &buf[..len])?;
            } else {
                let state = AccountState::with_balance(balance.clone());
                let bytes = serialize_stack_value_native(&state.to_stack_value())?;
                engine.put_storage_item(context, &key, &bytes)?;
            }
            "put"
        };
        if watched {
            watched_event!(
                engine,
                account = %account,
                previous_balance = %previous_balance,
                next_balance = %balance,
                op,
                "watched GAS account balance change"
            );
        }
        Ok(())
    }

    fn adjust_total_supply(
        &self,
        context: &StorageContext,
        engine: &mut ApplicationEngine,
        delta: &BigInt,
    ) -> CoreResult<BigInt> {
        let snapshot = engine.snapshot_cache();
        let snapshot_ref = snapshot.as_ref();
        let current = self.total_supply_snapshot(snapshot_ref);
        let updated = current + delta;
        if updated.is_negative() {
            return Err(CoreError::native_contract(
                "Total supply cannot be negative".to_string(),
            ));
        }

        let key = Self::total_supply_suffix();
        // Match C# FungibleToken.Burn: keep PREFIX_TOTAL_SUPPLY present with `[]`
        // (`BigInteger.Zero.ToByteArrayStandard()`) rather than deleting the key.
        let bytes = encode_bigint(&updated);
        engine.put_storage_item(context, &key, &bytes)?;
        Ok(updated)
    }

    /// Mints new GAS to the specified account.
    pub fn mint(
        &self,
        engine: &mut ApplicationEngine,
        account: &UInt160,
        amount: &BigInt,
        call_on_payment: bool,
    ) -> CoreResult<()> {
        self.mint_with_vm(engine, None, account, amount, call_on_payment)
    }

    /// Variant of [`Self::mint`] accepting the active scoped
    /// [`neo_vm::ExecutionEngine`] when invoked from inside a host syscall.
    pub(crate) fn mint_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        account: &UInt160,
        amount: &BigInt,
        call_on_payment: bool,
    ) -> CoreResult<()> {
        if amount.is_zero() {
            return Ok(());
        }

        // Validate amount is non-negative
        PermissionValidator::validate_non_negative(amount, "Mint amount")?;

        let context = engine.get_native_storage_context(&self.hash())?;
        let snapshot = engine.snapshot_cache();
        let snapshot_ref = snapshot.as_ref();
        let balance = self.balance_of_snapshot(snapshot_ref, account)?;
        watched_supply_change!(engine, account, amount, balance, "watched GAS mint");

        // Use safe arithmetic
        let new_balance = SafeArithmetic::safe_add(&balance, amount)?;
        self.write_account_balance(&context, engine, account, &new_balance)?;
        self.adjust_total_supply(&context, engine, amount)?;
        self.ft_emit_transfer(engine, None, Some(account), amount)?;

        if call_on_payment {
            self.ft_invoke_nep17_payment_inline_with_vm(
                engine,
                vm,
                account,
                None,
                amount,
                StackItem::null(),
            )?;
        }
        Ok(())
    }

    /// Burns GAS from the specified account.
    pub fn burn(
        &self,
        engine: &mut ApplicationEngine,
        account: &UInt160,
        amount: &BigInt,
    ) -> CoreResult<()> {
        if amount.is_zero() {
            return Ok(());
        }

        // Validate amount is non-negative
        PermissionValidator::validate_non_negative(amount, "Burn amount")?;

        let snapshot = engine.snapshot_cache();
        let snapshot_ref = snapshot.as_ref();
        let balance = self.balance_of_snapshot(snapshot_ref, account)?;
        watched_supply_change!(engine, account, amount, balance, "watched GAS burn");

        // Validate balance is sufficient
        if balance < *amount {
            return Err(CoreError::native_contract(
                "Insufficient balance for burn".to_string(),
            ));
        }

        // Use safe arithmetic
        let new_balance = SafeArithmetic::safe_sub(&balance, amount)?;

        let context = engine.get_native_storage_context(&self.hash())?;
        self.write_account_balance(&context, engine, account, &new_balance)?;
        let negative = -amount;
        self.adjust_total_supply(&context, engine, &negative)?;
        self.ft_emit_transfer(engine, Some(account), None, amount)?;

        Ok(())
    }

    /// Gets total supply from a snapshot (used by RPC/tests).
    pub fn total_supply_snapshot<S>(&self, snapshot: &S) -> BigInt
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = Self::total_supply_key();
        snapshot
            .try_get(&key)
            .map_or_else(BigInt::zero, |item| item.to_bigint())
    }

    /// Reads the balance of `account` from the snapshot.
    ///
    /// Missing account keys are zero. Corrupt present storage returns `Err`
    /// (C# `GetInteroperable` fail-closed).
    pub fn balance_of_snapshot<S>(&self, snapshot: &S, account: &UInt160) -> CoreResult<BigInt>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, account);
        let Some(item) = snapshot.try_get(&key) else {
            return Ok(BigInt::zero());
        };
        Ok(Self::account_state_from_item(&item)?.balance)
    }
}

impl FungibleToken for GasToken {
    fn ft_symbol(&self) -> &str {
        Self::SYMBOL
    }

    fn ft_decimals(&self) -> u8 {
        Self::DECIMALS
    }

    fn ft_total_supply(&self, engine: &ApplicationEngine) -> CoreResult<BigInt> {
        let snapshot = engine.snapshot_cache();
        Ok(self.total_supply_snapshot(snapshot.as_ref()))
    }

    fn ft_balance_of(&self, engine: &ApplicationEngine, account: &UInt160) -> CoreResult<BigInt> {
        let snapshot = engine.snapshot_cache();
        self.balance_of_snapshot(snapshot.as_ref(), account)
    }
}

mod metadata;
mod native_impl;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_account_state_codec_matches_binary_serializer() {
        let cases = [
            BigInt::from(0i64),
            BigInt::from(1i64),
            BigInt::from(127i64),
            BigInt::from(128i64),
            BigInt::from(255i64),
            BigInt::from(256i64),
            BigInt::from(50_000_000i64),
            BigInt::from(i64::MAX),
            BigInt::from(i128::MAX),
            BigInt::from(1u128 << 127) * 1000i64,
        ];
        for balance in cases {
            let state = AccountState::with_balance(balance.clone());
            let expected =
                serialize_stack_value_native(&state.to_stack_value()).expect("canonical");
            let (buf, len) = GasToken::encode_account_state_fast(&balance).expect("fast encode");
            assert_eq!(
                &buf[..len],
                expected.as_slice(),
                "encoded mismatch for balance {balance}"
            );
            let decoded = GasToken::decode_account_state_fast(&expected).expect("fast decode");
            assert_eq!(decoded.balance, balance);

            if let Some(val_i128) = num_traits::ToPrimitive::to_i128(&balance) {
                let (buf128, len128) = GasToken::encode_account_state_i128_fast(val_i128);
                assert_eq!(&buf128[..len128], expected.as_slice());

                let (le_buf, le_len) = GasToken::encode_i128_signed_le(val_i128);
                assert_eq!(&le_buf[..le_len], encode_bigint(&balance).as_slice());
            }
        }
    }

    #[test]
    fn zero_address_transfer_without_calling_script_or_witness_is_rejected() {
        use crate::application_engine::NativeContract as AppNativeContract;

        let gas = GasToken::new();
        let snapshot =
            std::sync::Arc::new(neo_storage::persistence::PersistenceDataCache::new(false));
        let from = UInt160::zero();
        let to = UInt160::from_bytes(&[0x22; 20]).expect("to account");
        let balance_key = StorageKey::create_with_uint160(GasToken::ID, ACCOUNT_PREFIX, &from);
        let (encoded, len) = GasToken::encode_account_state_i128_fast(1_000_000);
        snapshot.add(
            balance_key,
            StorageItem::from_bytes(encoded[..len].to_vec()),
        );

        let mut engine = ApplicationEngine::new(
            neo_primitives::TriggerType::Application,
            None,
            snapshot.clone(),
            None,
            neo_protocol::ProtocolSettings::default(),
            10_0000_0000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine");
        assert_eq!(engine.get_calling_script_hash(), None);

        let args = vec![
            from.to_bytes(),
            to.to_bytes(),
            encode_bigint(&BigInt::from(100)),
            Vec::new(),
        ];
        assert_eq!(
            gas.transfer(&mut engine, &args).expect("transfer result"),
            vec![0]
        );

        let direct = gas
            .try_direct_transfer_plain_i128(&mut engine, &from, &to, 100)
            .expect("direct transfer handled");
        assert_eq!(direct, None);
        assert_eq!(
            gas.balance_of_snapshot(snapshot.as_ref(), &from)
                .expect("from balance"),
            BigInt::from(1_000_000)
        );
        assert_eq!(
            gas.balance_of_snapshot(snapshot.as_ref(), &to)
                .expect("to balance"),
            BigInt::zero()
        );
    }

    #[test]
    fn corrupt_account_storage_fails_closed_on_mint_burn_and_balance() {
        let gas = GasToken::new();
        let snapshot =
            std::sync::Arc::new(neo_storage::persistence::PersistenceDataCache::new(false));
        let account = UInt160::from_bytes(&[0x44; 20]).expect("account");
        let key = StorageKey::create_with_uint160(GasToken::ID, ACCOUNT_PREFIX, &account);
        // Present but non-canonical bytes (not a Struct AccountState).
        snapshot.add(key, StorageItem::from_bytes(vec![0x01, 0x02, 0x03]));

        assert!(
            gas.balance_of_snapshot(snapshot.as_ref(), &account)
                .is_err(),
            "corrupt present account bytes must fail closed"
        );

        let mut engine = ApplicationEngine::new(
            neo_primitives::TriggerType::Application,
            None,
            snapshot,
            None,
            neo_protocol::ProtocolSettings::default(),
            10_0000_0000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine");

        let mint_err = gas
            .mint(&mut engine, &account, &BigInt::from(1), false)
            .expect_err("mint must fault on corrupt account storage");
        assert!(
            mint_err.to_string().contains("AccountState")
                || mint_err.to_string().contains("Invalid"),
            "unexpected mint error: {mint_err}"
        );

        let burn_err = gas
            .burn(&mut engine, &account, &BigInt::from(1))
            .expect_err("burn must fault on corrupt account storage");
        assert!(
            burn_err.to_string().contains("AccountState")
                || burn_err.to_string().contains("Invalid"),
            "unexpected burn error: {burn_err}"
        );
    }

    #[test]
    fn on_persist_faults_when_primary_index_out_of_bounds_even_with_zero_fee() {
        let gas = GasToken::new();
        let snapshot =
            std::sync::Arc::new(neo_storage::persistence::PersistenceDataCache::new(false));
        let settings = neo_protocol::ProtocolSettings::testnet();
        let mut block = neo_protocol::payloads::Block::new();
        block.header.set_index(1);
        block
            .header
            .set_primary_index(u8::try_from(settings.validators_count).unwrap_or(7));

        let mut engine = ApplicationEngine::new(
            neo_primitives::TriggerType::OnPersist,
            None,
            snapshot,
            Some(block),
            settings,
            10_0000_0000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine");

        let err = gas
            .on_persist(&mut engine)
            .expect_err("out-of-bounds primary_index must fault like C# GasToken.cs:56");
        assert!(
            err.to_string().contains("PrimaryIndex"),
            "unexpected error: {err}"
        );
    }

    fn test_engine(
        snapshot: std::sync::Arc<neo_storage::persistence::PersistenceDataCache>,
    ) -> ApplicationEngine {
        ApplicationEngine::new(
            neo_primitives::TriggerType::Application,
            None,
            snapshot,
            None,
            neo_protocol::ProtocolSettings::default(),
            10_0000_0000,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine")
    }

    #[test]
    fn i128_fast_decoder_rejects_present_empty_account_bytes() {
        assert_eq!(GasToken::decode_account_balance_i128_fast(&[]), None);
        assert_eq!(
            GasToken::decode_account_balance_i128_fast(&[0x01, 0x02, 0x03]),
            None
        );

        let (encoded, len) = GasToken::encode_account_state_i128_fast(50_000_000);
        assert_eq!(
            GasToken::decode_account_balance_i128_fast(&encoded[..len]),
            Some(50_000_000)
        );
        let (zero, zero_len) = GasToken::encode_account_state_i128_fast(0);
        assert_eq!(
            GasToken::decode_account_balance_i128_fast(&zero[..zero_len]),
            Some(0)
        );
    }

    #[test]
    fn missing_account_key_is_zero_present_empty_fails_closed() {
        let gas = GasToken::new();
        let snapshot =
            std::sync::Arc::new(neo_storage::persistence::PersistenceDataCache::new(false));
        let missing = UInt160::from_bytes(&[0x11; 20]).expect("missing account");
        let empty = UInt160::from_bytes(&[0x22; 20]).expect("empty account");
        let valid = UInt160::from_bytes(&[0x33; 20]).expect("valid account");

        snapshot.add(
            StorageKey::create_with_uint160(GasToken::ID, ACCOUNT_PREFIX, &empty),
            StorageItem::from_bytes(Vec::new()),
        );
        let (encoded, len) = GasToken::encode_account_state_i128_fast(1_234_567);
        snapshot.add(
            StorageKey::create_with_uint160(GasToken::ID, ACCOUNT_PREFIX, &valid),
            StorageItem::from_bytes(encoded[..len].to_vec()),
        );

        assert_eq!(
            gas.balance_of_snapshot(snapshot.as_ref(), &missing)
                .expect("missing key is zero"),
            BigInt::zero()
        );
        assert!(
            gas.balance_of_snapshot(snapshot.as_ref(), &empty).is_err(),
            "present empty account bytes must fail closed"
        );
        assert_eq!(
            gas.balance_of_snapshot(snapshot.as_ref(), &valid)
                .expect("valid i128 balance"),
            BigInt::from(1_234_567)
        );
        assert_eq!(
            gas.balance_with_presence_i128_snapshot(snapshot.as_ref(), &missing),
            Some((0, false))
        );
        assert_eq!(
            gas.balance_with_presence_i128_snapshot(snapshot.as_ref(), &empty),
            None
        );
        assert_eq!(
            gas.balance_with_presence_i128_snapshot(snapshot.as_ref(), &valid),
            Some((1_234_567, true))
        );
    }

    #[test]
    fn mint_and_fast_mint_do_not_rewrite_present_empty_account() {
        let gas = GasToken::new();
        let snapshot =
            std::sync::Arc::new(neo_storage::persistence::PersistenceDataCache::new(false));
        let account = UInt160::from_bytes(&[0x55; 20]).expect("account");
        let key = StorageKey::create_with_uint160(GasToken::ID, ACCOUNT_PREFIX, &account);
        snapshot.add(key.clone(), StorageItem::from_bytes(Vec::new()));

        let mut engine = test_engine(snapshot.clone());
        let fast = gas
            .try_mint_plain_i128(&mut engine, gas.hash(), &account, 100)
            .expect("fast mint result");
        assert!(
            !fast,
            "present empty account must miss the i128 mint fast path"
        );
        assert_eq!(
            snapshot
                .try_get(&key)
                .expect("corrupt row remains")
                .value_bytes()
                .as_ref(),
            &[] as &[u8]
        );

        let mint_err = gas
            .mint(&mut engine, &account, &BigInt::from(100), false)
            .expect_err("mint must fault on present empty account storage");
        assert!(
            mint_err.to_string().contains("AccountState")
                || mint_err.to_string().contains("Invalid"),
            "unexpected mint error: {mint_err}"
        );
        assert_eq!(
            snapshot
                .try_get(&key)
                .expect("corrupt row remains after mint fault")
                .value_bytes()
                .as_ref(),
            &[] as &[u8]
        );
    }

    #[test]
    fn transfer_present_empty_from_faults_instead_of_zero_balance() {
        let gas = GasToken::new();
        let snapshot =
            std::sync::Arc::new(neo_storage::persistence::PersistenceDataCache::new(false));
        let from = UInt160::from_bytes(&[0x66; 20]).expect("from");
        let to = UInt160::from_bytes(&[0x77; 20]).expect("to");
        let from_key = StorageKey::create_with_uint160(GasToken::ID, ACCOUNT_PREFIX, &from);
        snapshot.add(from_key.clone(), StorageItem::from_bytes(Vec::new()));

        let mut engine = test_engine(snapshot.clone());
        let err = gas
            .transfer_internal(
                &mut engine,
                &from,
                &to,
                &BigInt::from(1),
                StackItem::null(),
                false,
            )
            .expect_err("present empty from must fault, not return insufficient-balance false");
        assert!(
            err.to_string().contains("AccountState") || err.to_string().contains("Invalid"),
            "unexpected transfer error: {err}"
        );
        assert_eq!(
            snapshot
                .try_get(&from_key)
                .expect("corrupt from row remains")
                .value_bytes()
                .as_ref(),
            &[] as &[u8]
        );
        assert!(
            snapshot
                .try_get(&StorageKey::create_with_uint160(
                    GasToken::ID,
                    ACCOUNT_PREFIX,
                    &to
                ))
                .is_none(),
            "transfer must not credit `to` from a corrupt empty `from`"
        );
    }

    #[test]
    fn transfer_missing_from_is_insufficient_balance_and_valid_i128_still_works() {
        let gas = GasToken::new();
        let snapshot =
            std::sync::Arc::new(neo_storage::persistence::PersistenceDataCache::new(false));
        let missing_from = UInt160::from_bytes(&[0x88; 20]).expect("missing from");
        let funded_from = UInt160::from_bytes(&[0x99; 20]).expect("funded from");
        let to = UInt160::from_bytes(&[0xaa; 20]).expect("to");
        let (encoded, len) = GasToken::encode_account_state_i128_fast(1_000);
        snapshot.add(
            StorageKey::create_with_uint160(GasToken::ID, ACCOUNT_PREFIX, &funded_from),
            StorageItem::from_bytes(encoded[..len].to_vec()),
        );

        let mut engine = test_engine(snapshot.clone());
        assert!(
            !gas.transfer_internal(
                &mut engine,
                &missing_from,
                &to,
                &BigInt::from(1),
                StackItem::null(),
                false,
            )
            .expect("missing from is zero balance"),
            "missing from key must be treated as insufficient balance"
        );

        assert!(
            gas.transfer_internal(
                &mut engine,
                &funded_from,
                &to,
                &BigInt::from(250),
                StackItem::null(),
                false,
            )
            .expect("valid i128 transfer")
        );
        assert_eq!(
            gas.balance_of_snapshot(snapshot.as_ref(), &funded_from)
                .expect("from balance"),
            BigInt::from(750)
        );
        assert_eq!(
            gas.balance_of_snapshot(snapshot.as_ref(), &to)
                .expect("to balance"),
            BigInt::from(250)
        );
    }
}
