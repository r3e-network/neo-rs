//! GAS token `NativeContract` implementation.
//!
//! Migrated from `neo-core/src/smart_contract/native/gas_token/native_impl.rs`.
//! Import adaptation: `crate::error::*` → `crate::error::*`;
//! `crate::impl_native_contract` → `crate::impl_native_contract`;
//! `crate::persistence::read_only_store::*` →
//! `neo_storage::persistence::read_only_store::*`;
//! `crate::protocol_settings::ProtocolSettings` → `neo_protocol::ProtocolSettings`;
//! `crate::smart_contract::application_engine::*` →
//! `crate::application_engine::*`; `crate::smart_contract::manifest::*`
//! → `crate::manifest::*`; `crate::smart_contract::native::*` →
//! `crate::native::*`; `crate::smart_contract::storage_key::StorageKey` →
//! `neo_storage::StorageKey`; `crate::smart_contract::Contract` →
//! `crate::contract::Contract`.

use super::GasToken;
use crate::application_engine::ApplicationEngine;
use crate::error::{CoreError, CoreResult};
use crate::impl_native_contract;
use crate::native::fungible_token::PREFIX_ACCOUNT as ACCOUNT_PREFIX;
use crate::native::{LedgerContract, NativeContract, NativeHelpers, NeoToken, PolicyContract};
use crate::storage_context::StorageContext;
use neo_cryptography::Hex;
use neo_primitives::UInt160;
use neo_protocol::Hardfork;
use neo_storage::persistence::read_only_store::ReadOnlyStoreGeneric;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::StackItem;
use num_bigint::BigInt;

fn emit_gas_transfer_notification_i128(
    engine: &mut ApplicationEngine,
    contract_hash: UInt160,
    from: Option<&UInt160>,
    to: Option<&UInt160>,
    amount: i128,
) -> CoreResult<()> {
    // All callers (`GasToken::on_persist`, `try_direct_transfer_plain_i128`, and
    // the `NeoToken::post_persist` fast mint) are terminal native operations
    // after which no VM script can observe `System.Runtime.GetNotifications`.
    // When receipts, event streams, diagnostics, and verification are all
    // disabled, skip building unused `NotifyEventArgs` payloads.
    if engine.can_skip_unobserved_terminal_notification() {
        return Ok(());
    }
    let amount_item = if let Ok(small) = i64::try_from(amount) {
        StackItem::from_i64(small)
    } else {
        StackItem::from_int(BigInt::from(amount))
    };
    let from_item = from.map_or_else(StackItem::null, |addr| {
        StackItem::from_byte_string(addr.as_byte_slice().as_slice())
    });
    let to_item = to.map_or_else(StackItem::null, |addr| {
        StackItem::from_byte_string(addr.as_byte_slice().as_slice())
    });
    engine
        .send_notification(
            contract_hash,
            "Transfer",
            vec![from_item, to_item, amount_item],
        )
        .map_err(CoreError::native_contract)
}

impl GasToken {
    fn flush_pending_sender_burns_fast(
        &self,
        context: &StorageContext,
        engine: &mut ApplicationEngine,
        pending: &mut Vec<(UInt160, i128)>,
        pending_index: &mut rustc_hash::FxHashMap<UInt160, usize>,
    ) -> CoreResult<()> {
        if pending.is_empty() {
            return Ok(());
        }
        pending_index.clear();
        for (sender, new_balance) in pending.drain(..) {
            if new_balance == 0 {
                let mut sender_suffix = [0u8; 1 + neo_primitives::UINT160_SIZE];
                sender_suffix[0] = ACCOUNT_PREFIX;
                sender_suffix[1..].copy_from_slice(&sender.as_bytes());
                engine.delete_storage_item(context, &sender_suffix)?;
            } else {
                let sender_key = StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, &sender);
                let (buf, len) = Self::encode_account_state_i128_fast(new_balance);
                engine.put_native_storage_item_with_hint(
                    context,
                    sender_key,
                    StorageItem::from_slice(&buf[..len]),
                    true,
                )?;
            }
        }
        Ok(())
    }

    fn flush_total_supply_delta_fast(
        &self,
        context: &StorageContext,
        engine: &mut ApplicationEngine,
        net_delta: i128,
    ) -> CoreResult<()> {
        if net_delta == 0 {
            return Ok(());
        }
        let snapshot = engine.snapshot_cache();
        let supply_key = Self::total_supply_key();
        let (supply_existed, current_opt) = match snapshot.try_get(&supply_key) {
            Some(item) => (
                true,
                Self::decode_i128_signed_le(item.value_bytes().as_ref()),
            ),
            None => (false, Some(0)),
        };
        drop(snapshot);
        if let Some(current) = current_opt
            && let Some(new_supply) = current.checked_add(net_delta)
        {
            if new_supply < 0 {
                return Err(CoreError::native_contract(
                    "Total supply cannot be negative".to_string(),
                ));
            }
            let (buf, len) = Self::encode_i128_signed_le(new_supply);
            // Match C# FungibleToken.Burn: keep PREFIX_TOTAL_SUPPLY present with `[]` when zero.
            engine.put_native_storage_item_with_hint(
                context,
                supply_key,
                StorageItem::from_slice(&buf[..len]),
                supply_existed,
            )?;
            return Ok(());
        }
        let delta = BigInt::from(net_delta);
        self.adjust_total_supply(context, engine, &delta)
            .map(|_| ())
    }

    /// Fast canonical-equivalent GAS mint for `OnPersist` network-fee rewards
    /// and `PostPersist` committee rewards when account/total-supply state is
    /// canonical `i128` and no account is watched. Returns `Ok(false)` before
    /// any write on any non-fast condition so the caller falls back to the
    /// canonical `mint` path.
    pub(crate) fn try_mint_plain_i128(
        &self,
        engine: &mut ApplicationEngine,
        contract_hash: UInt160,
        account: &UInt160,
        amount: i128,
    ) -> CoreResult<bool> {
        if amount <= 0 || Self::has_watched_account() {
            return Ok(false);
        }
        let context = engine.get_native_storage_context(&contract_hash)?;
        let snapshot = engine.snapshot_cache();
        let account_key = StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, account);
        let (account_existed, balance) = match snapshot.try_get(&account_key) {
            None => (false, 0i128),
            Some(item) => {
                match Self::decode_account_balance_i128_fast(item.value_bytes().as_ref()) {
                    Some(value) if value >= 0 => (true, value),
                    _ => return Ok(false),
                }
            }
        };
        let Some(new_balance) = balance.checked_add(amount) else {
            return Ok(false);
        };
        let supply_key = Self::total_supply_key();
        let (supply_existed, supply) = match snapshot.try_get(&supply_key) {
            None => (false, 0i128),
            Some(item) => {
                let bytes = item.value_bytes();
                let decoded = if bytes.is_empty() {
                    Some(0)
                } else {
                    Self::decode_i128_signed_le(bytes.as_ref())
                };
                match decoded {
                    Some(value) if value >= 0 => (true, value),
                    _ => return Ok(false),
                }
            }
        };
        let Some(new_supply) = supply.checked_add(amount) else {
            return Ok(false);
        };
        drop(snapshot);

        let (account_buf, account_len) = Self::encode_account_state_i128_fast(new_balance);
        let (supply_buf, supply_len) = Self::encode_i128_signed_le(new_supply);
        engine.put_native_storage_items_batch_with_hints_array(
            &context,
            [
                (
                    account_key,
                    StorageItem::from_slice(&account_buf[..account_len]),
                    account_existed,
                ),
                (
                    supply_key,
                    StorageItem::from_slice(&supply_buf[..supply_len]),
                    supply_existed,
                ),
            ],
        )?;
        emit_gas_transfer_notification_i128(engine, contract_hash, None, Some(account), amount)?;
        Ok(true)
    }

    fn try_direct_transfer_plain_i128_inner(
        &self,
        engine: &mut ApplicationEngine,
        from: &UInt160,
        to: &UInt160,
        amount: i128,
        witness_prechecked: bool,
    ) -> CoreResult<Option<bool>> {
        if amount < 0 || Self::has_watched_account() {
            return Ok(None);
        }
        let contract_hash = self.hash();
        if !witness_prechecked
            && engine.check_witness_hash_direct_entry(from, &contract_hash) != Some(true)
        {
            return Ok(None);
        }
        if amount == 0 {
            // Match Neo C# `FungibleToken.Transfer`: reads `keyFrom` (never `keyTo`) even on zero-amount transfers.
            if engine.snapshot_cache().is_observing_reads() {
                let from_key = StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, from);
                let _ = engine.snapshot_cache().try_get(&from_key);
            }
            emit_gas_transfer_notification_i128(engine, contract_hash, Some(from), Some(to), 0)?;
            return Ok(Some(true));
        }

        let snapshot = engine.snapshot_cache();
        let from_key = StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, from);
        let Some(from_balance) = snapshot.try_get(&from_key).map_or(Some(0), |item| {
            Self::decode_account_balance_i128_fast(item.value_bytes().as_ref())
        }) else {
            return Ok(None);
        };
        if from_balance < amount {
            return Ok(None);
        }

        if from == to {
            if from_balance.checked_add(amount).is_none() {
                return Ok(None);
            }
            drop(snapshot);
            emit_gas_transfer_notification_i128(
                engine,
                contract_hash,
                Some(from),
                Some(to),
                amount,
            )?;
            return Ok(Some(true));
        }

        let to_key = StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, to);
        let (to_existed, Some(to_balance)) = (match snapshot.try_get(&to_key) {
            Some(item) => (
                true,
                Self::decode_account_balance_i128_fast(item.value_bytes().as_ref()),
            ),
            None => (false, Some(0)),
        }) else {
            return Ok(None);
        };
        let new_from = from_balance - amount;
        let Some(new_to) = to_balance.checked_add(amount) else {
            return Ok(None);
        };
        drop(snapshot);

        let context = StorageContext {
            id: Self::ID,
            is_read_only: false,
        };
        let (to_buf, to_len) = Self::encode_account_state_i128_fast(new_to);
        if new_from == 0 {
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
            let (from_buf, from_len) = Self::encode_account_state_i128_fast(new_from);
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

        emit_gas_transfer_notification_i128(engine, contract_hash, Some(from), Some(to), amount)?;
        Ok(Some(true))
    }

    fn emit_canonical_transfer_and_callback_i64(
        &self,
        engine: &mut ApplicationEngine,
        contract_hash: UInt160,
        from: &UInt160,
        to: &UInt160,
        amount_i64: i64,
        data: &StackItem,
    ) -> CoreResult<()> {
        let from_item = StackItem::from_byte_string(from.as_byte_slice().as_slice());
        let to_item = StackItem::from_byte_string(to.as_byte_slice().as_slice());
        let amount_item = StackItem::from_i64(amount_i64);
        engine
            .send_notification(
                contract_hash,
                "Transfer",
                vec![from_item.clone(), to_item, amount_item],
            )
            .map_err(CoreError::native_contract)?;
        if engine.is_deployed_contract_cached(to)? {
            engine.queue_contract_call_from_native(
                contract_hash,
                *to,
                "onNEP17Payment",
                false,
                vec![from_item, StackItem::from_i64(amount_i64), data.clone()],
            );
        }
        Ok(())
    }

    fn try_transfer_stack_items(
        &self,
        engine: &mut ApplicationEngine,
        args: &[StackItem],
    ) -> Option<CoreResult<StackItem>> {
        if args.len() != 4 || Self::has_watched_account() {
            return None;
        }
        let StackItem::ByteString(from_bytes) = &args[0] else {
            return None;
        };
        if from_bytes.len() != neo_primitives::UINT160_SIZE {
            return None;
        }
        let StackItem::ByteString(to_bytes) = &args[1] else {
            return None;
        };
        if to_bytes.len() != neo_primitives::UINT160_SIZE {
            return None;
        }
        let amount_i64 = args[2]
            .try_to_i64()
            .filter(|_| matches!(args[2], StackItem::Integer(_)))?;
        if amount_i64 < 0 {
            return None;
        }
        let Ok(from) = UInt160::from_bytes(from_bytes) else {
            return None;
        };
        let Ok(to) = UInt160::from_bytes(to_bytes) else {
            return None;
        };
        let amount = i128::from(amount_i64);
        let data = &args[3];

        let witness_verified = if engine.get_calling_script_hash() == Some(from) {
            true
        } else {
            match engine.check_witness_hash(&from) {
                Ok(v) => v,
                Err(err) => return Some(Err(err)),
            }
        };
        if !witness_verified {
            return Some(Ok(StackItem::from_bool(false)));
        }

        let contract_hash = self.hash();
        if amount == 0 {
            // Match Neo C# `FungibleToken.Transfer`: reads `keyFrom` (never `keyTo`) even on zero-amount transfers.
            if engine.snapshot_cache().is_observing_reads() {
                let from_key = StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, &from);
                let _ = engine.snapshot_cache().try_get(&from_key);
            }
            return Some(
                self.emit_canonical_transfer_and_callback_i64(
                    engine,
                    contract_hash,
                    &from,
                    &to,
                    0,
                    data,
                )
                .map(|()| StackItem::from_bool(true)),
            );
        }

        let snapshot = engine.snapshot_cache();
        let from_key = StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, &from);
        let from_balance = match snapshot.try_get(&from_key) {
            Some(item) => {
                let val = Self::decode_account_balance_i128_fast(item.value_bytes().as_ref())?;
                if val < 0 {
                    return None;
                }
                val
            }
            None => return Some(Ok(StackItem::from_bool(false))),
        };
        if from_balance < amount {
            return Some(Ok(StackItem::from_bool(false)));
        }

        if from == to {
            from_balance.checked_add(amount)?;
            drop(snapshot);
            return Some(
                self.emit_canonical_transfer_and_callback_i64(
                    engine,
                    contract_hash,
                    &from,
                    &to,
                    amount_i64,
                    data,
                )
                .map(|()| StackItem::from_bool(true)),
            );
        }

        let to_key = StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, &to);
        let (to_existed, to_balance) = match snapshot.try_get(&to_key) {
            Some(item) => {
                let val = Self::decode_account_balance_i128_fast(item.value_bytes().as_ref())?;
                if val < 0 {
                    return None;
                }
                (true, val)
            }
            None => (false, 0i128),
        };
        let new_from = from_balance - amount;
        let new_to = to_balance.checked_add(amount)?;
        drop(snapshot);

        let context = StorageContext {
            id: Self::ID,
            is_read_only: false,
        };
        let (to_buf, to_len) = Self::encode_account_state_i128_fast(new_to);
        let write_result = if new_from == 0 {
            let mut from_suffix = [0u8; 1 + neo_primitives::UINT160_SIZE];
            from_suffix[0] = ACCOUNT_PREFIX;
            from_suffix[1..].copy_from_slice(&from.as_bytes());
            engine
                .delete_storage_item(&context, &from_suffix)
                .and_then(|()| {
                    engine.put_native_storage_item_with_hint(
                        &context,
                        to_key,
                        StorageItem::from_slice(&to_buf[..to_len]),
                        to_existed,
                    )
                })
        } else {
            let (from_buf, from_len) = Self::encode_account_state_i128_fast(new_from);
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
            )
        };
        if let Err(err) = write_result {
            return Some(Err(err));
        }

        Some(
            self.emit_canonical_transfer_and_callback_i64(
                engine,
                contract_hash,
                &from,
                &to,
                amount_i64,
                data,
            )
            .map(|()| StackItem::from_bool(true)),
        )
    }
}

impl NativeContract for GasToken {
    impl_native_contract!(
        *super::GAS_HASH,
        Self::NAME,
        methods,
        events = event_descriptors
    );

    fn id(&self) -> i32 {
        Self::ID
    }

    fn try_invoke_stack_items(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        args: &[StackItem],
        _huyao_enabled: bool,
    ) -> Option<CoreResult<StackItem>> {
        match method {
            "symbol" if args.is_empty() => Some(Ok(StackItem::from_byte_string(b"GAS".as_slice()))),
            "decimals" if args.is_empty() => Some(Ok(StackItem::from_i64(8))),
            "transfer" => {
                if let Some(res) = self.try_transfer_stack_items(engine, args) {
                    return Some(res);
                }
                if args.len() != 4 {
                    return None;
                }
                let from_bytes = crate::native::helpers::stack_item_to_byte_arg(&args[0])?;
                let to_bytes = crate::native::helpers::stack_item_to_byte_arg(&args[1])?;
                let amount = crate::native::helpers::stack_item_to_int_arg(&args[2])?;
                if from_bytes.len() != neo_primitives::UINT160_SIZE
                    || to_bytes.len() != neo_primitives::UINT160_SIZE
                {
                    return None;
                }
                let from = UInt160::from_bytes(from_bytes.as_ref()).ok()?;
                let to = UInt160::from_bytes(to_bytes.as_ref()).ok()?;
                Some(
                    self.transfer_typed(engine, from, to, amount, args[3].clone())
                        .map(StackItem::from_bool),
                )
            }
            "balanceOf" => {
                if args.len() != 1 {
                    return None;
                }
                let StackItem::ByteString(bytes) = &args[0] else {
                    return None;
                };
                if bytes.len() != neo_primitives::UINT160_SIZE {
                    return None;
                }
                let account = UInt160::from_bytes(bytes).ok()?;
                let snapshot = engine.snapshot_cache();
                let bal = self.balance_of_i128_snapshot(snapshot.as_ref(), &account)?;
                Some(Ok(if let Ok(small) = i64::try_from(bal) {
                    StackItem::from_i64(small)
                } else {
                    StackItem::from_int(BigInt::from(bal))
                }))
            }
            "totalSupply" if args.is_empty() => {
                let snapshot = engine.snapshot_cache();
                let supply = self.total_supply_i128_snapshot(snapshot.as_ref())?;
                Some(Ok(if let Ok(small) = i64::try_from(supply) {
                    StackItem::from_i64(small)
                } else {
                    StackItem::from_int(BigInt::from(supply))
                }))
            }
            _ => None,
        }
    }

    fn try_direct_transfer_plain_i128(
        &self,
        engine: &mut ApplicationEngine,
        from: &UInt160,
        to: &UInt160,
        amount: i128,
    ) -> CoreResult<Option<bool>> {
        self.try_direct_transfer_plain_i128_inner(engine, from, to, amount, false)
    }

    fn try_direct_transfer_plain_i128_preauthorized(
        &self,
        engine: &mut ApplicationEngine,
        from: &UInt160,
        to: &UInt160,
        amount: i128,
    ) -> CoreResult<Option<bool>> {
        self.try_direct_transfer_plain_i128_inner(engine, from, to, amount, true)
    }

    fn is_active_with(
        &self,
        _hf_checker: &dyn Fn(Hardfork, u32) -> bool,
        _block_height: u32,
    ) -> bool {
        true
    }

    fn supported_standards_with(
        &self,
        _hf_checker: &dyn Fn(Hardfork, u32) -> bool,
        _block_height: u32,
    ) -> Vec<String> {
        Self::supported_standards_metadata()
    }

    fn initialize(&self, engine: &mut ApplicationEngine) -> CoreResult<()> {
        let snapshot = engine.snapshot_cache();
        if snapshot
            .as_ref()
            .try_get(&Self::total_supply_key())
            .is_some()
        {
            return Ok(());
        }

        let validators = engine.protocol_settings().standby_validators();
        if validators.is_empty() {
            return Ok(());
        }
        let account = NativeHelpers::get_bft_address(&validators);
        let amount = BigInt::from(engine.protocol_settings().initial_gas_distribution);
        self.mint(engine, &account, &amount, false)
    }

    fn on_persist(&self, engine: &mut ApplicationEngine) -> CoreResult<()> {
        // An empty block burns no system or network fee, so there is neither a
        // sender to debit nor a network fee to mint: the per-transaction loop
        // would not iterate and `total_network_fee` would stay zero. Return while
        // the block is still borrowed so the clone, the header hash, the snapshot
        // handle and the policy contract are never built.
        //
        // GasToken OnPersist has no height- or hardfork-dependent branch (both
        // the burn and the mint are driven purely by block transactions), so this
        // early return cannot hide a per-height transition.
        if let Some(block) = engine.persisting_block()
            && block.transactions.is_empty()
        {
            let vc =
                usize::try_from(engine.protocol_settings().validators_count.max(0)).unwrap_or(0);
            if vc == 0 || usize::from(block.header.primary_index()) < vc {
                return Ok(());
            }
        }

        let block = engine
            .persisting_block_arc()
            .ok_or_else(|| CoreError::native_contract("No persisting block available"))?;
        let contract_hash = self.hash();
        let context = StorageContext {
            id: Self::ID,
            is_read_only: false,
        };
        let watched_enabled = Self::has_watched_account();

        let mut total_network_fee: i64 = 0;
        let mut total_burned_fast: i128 = 0;
        let mut pending_sender_burns: Vec<(UInt160, i128)> = Vec::new();
        let mut pending_sender_index: rustc_hash::FxHashMap<UInt160, usize> =
            rustc_hash::FxHashMap::default();
        let snapshot = engine.snapshot_cache();
        let snapshot_ref = snapshot.as_ref();
        let policy = PolicyContract::new();

        // Burn system fee + network fee from each transaction sender, aggregating
        // non-adjacent repeat senders so each sender writes at most once per block.
        for tx in &block.transactions {
            let Some(sender) = tx.sender() else { continue };
            let total_fee = i128::from(tx.system_fee()) + i128::from(tx.network_fee());

            let burned_fast = if !watched_enabled && total_fee >= 0 {
                if total_fee == 0 {
                    true
                } else if let Some(next_total) = total_burned_fast.checked_add(total_fee) {
                    let existing_slot = pending_sender_index.get(&sender).copied();
                    let maybe_balance = match existing_slot {
                        Some(slot) => Some(pending_sender_burns[slot].1),
                        None => {
                            let sender_key =
                                StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, &sender);
                            snapshot_ref.try_get(&sender_key).map_or(Some(0), |item| {
                                Self::decode_account_balance_i128_fast(item.value_bytes().as_ref())
                            })
                        }
                    };
                    if let Some(balance) = maybe_balance
                        && balance >= total_fee
                    {
                        let new_balance = balance - total_fee;
                        if let Some(slot) = existing_slot {
                            pending_sender_burns[slot].1 = new_balance;
                        } else {
                            let slot = pending_sender_burns.len();
                            pending_sender_burns.push((sender, new_balance));
                            pending_sender_index.insert(sender, slot);
                        }
                        emit_gas_transfer_notification_i128(
                            engine,
                            contract_hash,
                            Some(&sender),
                            None,
                            total_fee,
                        )?;
                        total_burned_fast = next_total;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };

            if !burned_fast {
                self.flush_pending_sender_burns_fast(
                    &context,
                    engine,
                    &mut pending_sender_burns,
                    &mut pending_sender_index,
                )?;
                self.flush_total_supply_delta_fast(&context, engine, -total_burned_fast)?;
                total_burned_fast = 0;
                let burn_amount = BigInt::from(total_fee);
                if Self::is_watched_account(&sender) {
                    let block_hash = block.header.hash();
                    let pre_balance = self
                        .balance_of_snapshot(snapshot_ref, &sender)
                        .unwrap_or_default();
                    let sender_balance_key =
                        StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, &sender)
                            .to_array();
                    tracing::info!(
                        target: "neo",
                        block_index = block.index(),
                        block_hash = %block_hash,
                        tx_hash = %tx.hash(),
                        sender = %sender,
                        sender_balance_key = %format!("0x{}", Hex::encode(&sender_balance_key)),
                        system_fee = tx.system_fee(),
                        network_fee = tx.network_fee(),
                        burn_amount = %burn_amount,
                        pre_balance = %pre_balance,
                        "watched GAS on_persist sender burn preparation"
                    );
                }
                self.burn(engine, &sender, &burn_amount).map_err(|err| {
                    let block_hash = block.header.hash();
                    let pre_balance = self
                        .balance_of_snapshot(snapshot_ref, &sender)
                        .unwrap_or_default();
                    if pre_balance < burn_amount {
                        // Diagnostic: dump key state to understand why sender has insufficient GAS
                        let total_supply = self.total_supply_snapshot(snapshot_ref);
                        // Diagnostics only: a configuration without standby validators
                        // has no BFT address to report, and constructing one would
                        // panic inside the multi-sig script builder.
                        let bft_account = {
                            let validators = engine.protocol_settings().standby_validators();
                            (!validators.is_empty()).then(|| {
                                crate::native::helpers::NativeHelpers::get_bft_address(&validators)
                            })
                        };
                        let bft_balance = bft_account.and_then(|account| {
                            self.balance_of_snapshot(snapshot_ref, &account).ok()
                        });
                        let ledger = LedgerContract::new();
                        let current_idx = ledger.current_index(snapshot_ref).unwrap_or(999999);
                        tracing::warn!(
                            target: "neo",
                            block_index = block.index(),
                            block_hash = %block_hash,
                            tx_hash = %tx.hash(),
                            sender = %sender,
                            system_fee = tx.system_fee(),
                            network_fee = tx.network_fee(),
                            burn_amount = %burn_amount,
                            pre_balance = %pre_balance,
                            total_supply = %total_supply,
                            bft_address = ?bft_account,
                            bft_balance = ?bft_balance,
                            ledger_current_index = current_idx,
                            "insufficient sender balance before gas burn"
                        );
                    }
                    CoreError::native_contract(format!(
                        "GasToken burn failed at block {} ({block_hash}), tx {} sender {sender} (system_fee={}, network_fee={}, burn={burn_amount}, balance={pre_balance}): {err}",
                        block.index(),
                        tx.hash(),
                        tx.system_fee(),
                        tx.network_fee()
                    ))
                })?;
            }

            total_network_fee = total_network_fee.saturating_add(tx.network_fee());

            if !tx.attributes().is_empty() {
                total_network_fee = total_network_fee.saturating_sub(Self::notary_fee_deduction(
                    &policy,
                    snapshot_ref,
                    tx,
                )?);
            }
        }

        self.flush_pending_sender_burns_fast(
            &context,
            engine,
            &mut pending_sender_burns,
            &mut pending_sender_index,
        )?;

        if total_network_fee < 0 {
            self.flush_total_supply_delta_fast(&context, engine, -total_burned_fast)?;
            return Err(CoreError::native_contract(
                "Total network fee cannot be negative".to_string(),
            ));
        }

        // C# GasToken.cs:55-57 resolves `validators[PersistingBlock.PrimaryIndex]` and faults
        // with IndexOutOfRangeException when `PrimaryIndex` is out of bounds. Keep synthetic
        // zero-validator test networks working when `total_network_fee == 0`, while rejecting
        // any out-of-bounds `PrimaryIndex` whenever validators exist or fees are minted.
        let primary_index = block.header.primary_index() as usize;
        let neo_token = NeoToken::new();
        let validators = neo_token
            .get_next_block_validators_snapshot(
                snapshot_ref,
                usize::try_from(engine.protocol_settings().validators_count.max(0)).unwrap_or(0),
                engine.protocol_settings(),
            )
            .unwrap_or_else(|_| engine.protocol_settings().standby_validators());
        if !validators.is_empty() {
            let Some(primary_validator) = validators.get(primary_index) else {
                self.flush_total_supply_delta_fast(&context, engine, -total_burned_fast)?;
                return Err(CoreError::native_contract(format!(
                    "PrimaryIndex {primary_index} is out of range for {} validators",
                    validators.len()
                )));
            };

            // Mint total network fee to the primary consensus node, folding
            // `-total_burned_fast + total_network_fee` into one PREFIX_TOTAL_SUPPLY write
            // when the primary account takes the fast i128 path.
            if total_network_fee > 0 {
                let primary_account =
                    crate::contract::Contract::create_signature_contract(primary_validator.clone())
                        .script_hash();
                let amount = i128::from(total_network_fee);
                let mut folded_supply = false;
                if !watched_enabled {
                    let acct_key =
                        StorageKey::create_with_uint160(Self::ID, ACCOUNT_PREFIX, &primary_account);
                    let snap = engine.snapshot_cache();
                    let (acct_existed, acct_bal_opt) = match snap.try_get(&acct_key) {
                        Some(item) => (
                            true,
                            Self::decode_account_balance_i128_fast(item.value_bytes().as_ref()),
                        ),
                        None => (false, Some(0)),
                    };
                    drop(snap);
                    if let Some(acct_bal) = acct_bal_opt
                        && let Some(new_bal) = acct_bal.checked_add(amount)
                        && let Some(net_supply_delta) = amount.checked_sub(total_burned_fast)
                    {
                        let (buf, len) = Self::encode_account_state_i128_fast(new_bal);
                        engine.put_native_storage_item_with_hint(
                            &context,
                            acct_key,
                            StorageItem::from_slice(&buf[..len]),
                            acct_existed,
                        )?;
                        if net_supply_delta == 0 && engine.snapshot_cache().is_observing_reads() {
                            let _ = engine.snapshot_cache().try_get(&Self::total_supply_key());
                        }
                        self.flush_total_supply_delta_fast(&context, engine, net_supply_delta)?;
                        emit_gas_transfer_notification_i128(
                            engine,
                            contract_hash,
                            None,
                            Some(&primary_account),
                            amount,
                        )?;
                        folded_supply = true;
                    }
                }
                if !folded_supply {
                    self.flush_total_supply_delta_fast(&context, engine, -total_burned_fast)?;
                    if !self.try_mint_plain_i128(engine, contract_hash, &primary_account, amount)? {
                        let mint_amount = BigInt::from(total_network_fee);
                        self.mint(engine, &primary_account, &mint_amount, false)?;
                    }
                }
            } else {
                self.flush_total_supply_delta_fast(&context, engine, -total_burned_fast)?;
            }
        } else {
            self.flush_total_supply_delta_fast(&context, engine, -total_burned_fast)?;
        }

        Ok(())
    }
}
