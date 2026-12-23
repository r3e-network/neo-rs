//!
//! account.rs - Account blocking methods for PolicyContract
//!
//! Migrated from `neo-core/src/smart_contract/native/policy_contract/account.rs`.
//!
//! Import adaptation:
//! - `crate::smart_contract::native::neo_token::NeoToken` → `crate::native::neo_token::NeoToken`
//! - `crate::smart_contract::native::contract_management::ContractManagement` → `crate::native::contract_management::ContractManagement`
//! - `crate::smart_contract::native::TreasuryContract` → `crate::native::TreasuryContract`

use super::*;

impl PolicyContract {
    pub(super) fn is_blocked(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.len() != 1 {
            return Err(Error::native_contract(
                "isBlocked requires account argument".to_string(),
            ));
        }

        let account_bytes = &args[0];
        if account_bytes.len() != ADDRESS_SIZE {
            return Err(Error::native_contract(format!(
                "Invalid account hash length (must be {ADDRESS_SIZE} bytes)"
            )));
        }
        let account = UInt160::from_bytes(account_bytes)?;
        let context = engine.get_native_storage_context(&self.hash)?;
        let key = Self::blocked_account_suffix(&account);
        let blocked = engine.contains_storage_item(&context, &key);
        Ok(vec![u8::from(blocked)])
    }

    pub(super) fn block_account(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        self.block_account_with_vm(engine, None, args)
    }

    pub(super) fn block_account_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.len() != 1 {
            return Err(Error::native_contract(
                "blockAccount requires account argument".to_string(),
            ));
        }

        let account_bytes = &args[0];
        if account_bytes.len() != ADDRESS_SIZE {
            return Err(Error::native_contract(format!(
                "Invalid account hash length (must be {ADDRESS_SIZE} bytes)"
            )));
        }
        let account = UInt160::from_bytes(account_bytes)?;

        Self::assert_committee(engine)?;
        let blocked = self.block_account_internal_with_vm(engine, vm, &account)?;

        Ok(vec![u8::from(blocked)])
    }

    pub(super) fn unblock_account(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.len() != 1 {
            return Err(Error::native_contract(
                "unblockAccount requires account argument".to_string(),
            ));
        }

        let account_bytes = &args[0];
        if account_bytes.len() != ADDRESS_SIZE {
            return Err(Error::native_contract(format!(
                "Invalid account hash length (must be {ADDRESS_SIZE} bytes)"
            )));
        }
        let account = UInt160::from_bytes(account_bytes)?;

        Self::assert_committee(engine)?;

        let context = engine.get_native_storage_context(&self.hash)?;
        let key = Self::blocked_account_suffix(&account);
        if !engine.contains_storage_item(&context, &key) {
            return Ok(vec![0]);
        }

        engine.delete_storage_item(&context, &key)?;
        engine.invalidate_blocked_account_cache();
        if engine.is_hardfork_enabled(Hardfork::HfIara) {
            engine
                .send_notification(
                    self.hash,
                    "AccountUnblocked".to_string(),
                    vec![StackItem::from_byte_string(account.as_bytes().to_vec())],
                )
                .map_err(Error::invalid_operation)?;
        }
        Ok(vec![1])
    }

    pub(super) fn get_blocked_accounts(&self, engine: &mut ApplicationEngine) -> Result<Vec<u8>> {
        let context = engine.get_native_storage_context(&self.hash)?;
        let iterator = engine
            .find_storage_entries(
                &context,
                &[Self::PREFIX_BLOCKED_ACCOUNT],
                FindOptions::RemovePrefix | FindOptions::KeysOnly,
            )
            .native_err()?;

        let iterator_id = engine.store_storage_iterator(iterator).native_err()?;
        Ok(iterator_id.to_le_bytes().to_vec())
    }

    /// Resolves the GAS reward recipient applying the `HF_Huyao` blocked-account
    /// redirect to `TreasuryContract`.
    #[inline]
    #[must_use]
    pub fn reward_recipient_with_huyao_redirect(
        huyao_enabled: bool,
        is_blocked: bool,
        account: UInt160,
        treasury_hash: UInt160,
    ) -> UInt160 {
        if huyao_enabled && is_blocked {
            treasury_hash
        } else {
            account
        }
    }

    /// GAS recipient for the vote-revocation performed by `BlockAccountInternal`.
    ///
    /// C# v3.11.2:
    /// `await NEO.VoteInternal(engine, account, null, engine.IsHardforkEnabled(Hardfork.HF_Huyao) ? Treasury.Hash : account);`
    fn gas_recipient(engine: &ApplicationEngine) -> Option<UInt160> {
        engine
            .is_hardfork_enabled(Hardfork::HfHuyao)
            .then(|| crate::native::TreasuryContract::new().hash())
    }

    /// Blocks an account in the current snapshot (used by other native contracts).
    pub fn block_account_internal(
        &self,
        engine: &mut ApplicationEngine,
        account: &UInt160,
    ) -> Result<bool> {
        self.block_account_internal_with_vm(engine, None, account)
    }

    /// Variant of [`Self::block_account_internal`] accepting the active scoped
    /// [`neo_vm::ExecutionEngine`] when invoked from inside a host syscall.
    pub(crate) fn block_account_internal_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        account: &UInt160,
    ) -> Result<bool> {
        if engine.is_native_contract_hash(account) {
            return Err(Error::invalid_operation(
                "Cannot block a native contract.".to_string(),
            ));
        }

        let context = engine.get_native_storage_context(&self.hash)?;
        let key = Self::blocked_account_suffix(account);

        // C# PolicyContract.BlockAccountInternal:
        // if (engine.SnapshotCache.Contains(key)) return false;
        if engine.contains_storage_item(&context, &key) {
            return Ok(false);
        }

        if engine.is_hardfork_enabled(Hardfork::HfFaun) {
            use crate::native::neo_token::NeoToken;
            // We ignore the result of VoteInternal as C# does (await and forget return?)
            // C# `await NEO.VoteInternal(...)` returns bool, but BlockAccount continues regardless.
            let gas_recipient = Self::gas_recipient(engine);
            let _ =
                NeoToken::new().vote_internal_with_vm(engine, vm, account, None, gas_recipient)?;
        }

        // C# PolicyContract.BlockAccountInternal calls `engine.SnapshotCache.Add(key, ...)`,
        // which throws ArgumentException if a re-entrant `onNEP17Payment` callback during
        // `VoteInternal` (e.g. via `ContractManagement.destroy` or committee `blockAccount`)
        // already inserted the blocked-account entry.
        if engine.contains_storage_item(&context, &key) {
            return Err(Error::invalid_operation(
                "An item with the same key has already been added.".to_string(),
            ));
        }

        // Add to blocked list
        let value = if engine.is_hardfork_enabled(Hardfork::HfFaun) {
            let timestamp = engine
                .get_current_block_time()
                .map_err(Error::invalid_operation)?;
            Self::encode_u64(timestamp)
        } else {
            Vec::new()
        };

        engine.put_storage_item(&context, &key, &value)?;
        engine.invalidate_blocked_account_cache();
        if engine.is_hardfork_enabled(Hardfork::HfIara) {
            engine
                .send_notification(
                    self.hash,
                    "AccountBlocked".to_string(),
                    vec![StackItem::from_byte_string(account.as_bytes().to_vec())],
                )
                .map_err(Error::invalid_operation)?;
        }
        Ok(true)
    }

    /// Recovers funds from a blocked account after the required waiting period.
    ///
    /// **v3.9.1 note**: This method intentionally performs *read-only* access on
    /// the blocked-account storage entry (via `get_storage_item`).  The entry
    /// must NOT be written back or marked as `Changed` — only the GAS/NEP-17
    /// token transfer is executed.  Pre-Faun entries with empty data are
    /// migrated at the Faun activation block (see `native_impl.rs`).
    pub(super) fn recover_fund(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        self.recover_fund_with_vm(engine, None, args)
    }

    pub(super) fn recover_fund_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        mut vm: Option<&mut neo_vm::ExecutionEngine>,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        if args.len() != 2 {
            return Err(Error::native_contract(
                "recoverFund requires account and token arguments".to_string(),
            ));
        }

        let account = UInt160::from_bytes(&args[0])
            .map_err(|_| Error::native_contract("Invalid account hash"))?;
        let token = UInt160::from_bytes(&args[1])
            .map_err(|_| Error::native_contract("Invalid token hash"))?;

        Self::assert_almost_full_committee(engine)?;

        // 2. Check blocked time
        let context = engine.get_native_storage_context(&self.hash)?;
        let key = Self::blocked_account_suffix(&account);
        let block_data = engine
            .get_storage_item(&context, &key)
            .ok_or_else(|| Error::invalid_operation("Request not found."))?;

        // Parse timestamp from block_data
        let request_time = BigInt::from_signed_bytes_le(&block_data)
            .to_u64()
            .unwrap_or(0);

        let current_time = engine
            .get_current_block_time()
            .map_err(Error::invalid_operation)?;

        let elapsed = current_time.saturating_sub(request_time);
        if elapsed < Self::REQUIRED_TIME_FOR_RECOVER_FUND_MS {
            let remaining = Self::REQUIRED_TIME_FOR_RECOVER_FUND_MS - elapsed;
            let days = remaining / 86_400_000;
            let hours = (remaining % 86_400_000) / 3_600_000;
            let minutes = (remaining % 3_600_000) / 60_000;
            let seconds = (remaining % 60_000) / 1_000;
            let time_msg = if days > 0 {
                format!("{days}d {hours}h {minutes}m")
            } else if hours > 0 {
                format!("{hours}h {minutes}m {seconds}s")
            } else if minutes > 0 {
                format!("{minutes}m {seconds}s")
            } else {
                format!("{seconds}s")
            };

            return Err(Error::invalid_operation(format!(
                "Request must be signed at least 1 year ago. Remaining time: {time_msg}."
            )));
        }

        // 3. Confirm contract exists and is NEP-17
        let contract_state =
            crate::native::contract_management::ContractManagement::get_contract_from_snapshot(
                engine.snapshot_cache().as_ref(),
                &token,
            )?
            .ok_or_else(|| Error::invalid_operation(format!("Contract {token} does not exist.")))?;

        if !contract_state
            .manifest
            .supported_standards
            .contains(&"NEP-17".to_string())
        {
            return Err(Error::invalid_operation(format!(
                "Contract {token} does not implement NEP-17 standard."
            )));
        }

        let balance_item = call_nep17_method(
            engine,
            vm.as_deref_mut(),
            &account,
            &token,
            "balanceOf",
            vec![StackItem::from_byte_string(
                account.as_byte_slice().as_slice(),
            )],
        )?;

        let balance = balance_item
            .as_int()
            .map_err(|e| Error::native_contract(format!("Invalid balanceOf result: {e}")))?;

        if balance > num_bigint::BigInt::ZERO {
            let transfer_item = call_nep17_method(
                engine,
                vm,
                &account,
                &token,
                "transfer",
                vec![
                    StackItem::from_byte_string(account.as_byte_slice().as_slice()),
                    StackItem::from_byte_string(
                        crate::native::TreasuryContract::new()
                            .hash()
                            .as_byte_slice()
                            .as_slice(),
                    ),
                    StackItem::from_int(balance.clone()),
                    StackItem::Null,
                ],
            )?;

            let transfer_ok = transfer_item
                .as_bool()
                .map_err(|e| Error::native_contract(format!("Invalid transfer result: {e}")))?;

            if !transfer_ok {
                return Err(Error::invalid_operation(format!(
                    "Transfer of {balance} from {account} to {} failed in contract {token}.",
                    crate::native::TreasuryContract::new().hash()
                )));
            }

            engine
                .send_notification(
                    self.hash,
                    "RecoveredFund",
                    vec![StackItem::from_byte_string(
                        account.as_byte_slice().as_slice(),
                    )],
                )
                .native_err()?;

            return Ok(vec![1]);
        }

        Ok(vec![0])
    }
}

/// Calls `method` of the NEP-17 `token` on behalf of `account` requiring a return value
/// (C# `CallFromNativeContractAsync<T>`) and returns the value left on the evaluation stack.
fn call_nep17_method(
    engine: &mut ApplicationEngine,
    mut vm: Option<&mut neo_vm::ExecutionEngine>,
    account: &UInt160,
    token: &UInt160,
    method: &str,
    args: Vec<StackItem>,
) -> Result<StackItem> {
    crate::native::helpers::NativeHelpers::call_contract_method_with_vm(
        engine,
        vm.as_deref_mut(),
        account,
        token,
        method,
        true,
        args,
    )?;
    match vm {
        Some(vm) => vm.pop().map_err(|e| e.to_string()).native_err(),
        None => engine.pop().native_err(),
    }
}
