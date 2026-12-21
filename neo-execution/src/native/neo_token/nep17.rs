//!
//! nep17.rs - NEP-17 fungible token standard implementation
//!
//! Migrated from `neo-core/src/smart_contract/native/neo_token/nep17.rs`.
//! Import adaptation: `crate::smart_contract::native::security_fixes` ->
//! `crate::native::security_fixes`. Body preserved verbatim.

use super::*;
use crate::native::helpers::encode_bigint;
use crate::native::security_fixes::SafeArithmetic;

/// NEP-17 and governance method implementations
impl NeoToken {
    /// Reads an ECPoint public key from argument bytes (compressed 33B or uncompressed 65B).
    pub(super) fn read_public_key(&self, data: &[u8]) -> CoreResult<ECPoint> {
        ECPoint::from_bytes_with_curve(neo_cryptography::ECCurve::Secp256r1, data)
            .map_err(|err| CoreError::native_contract(err.to_string()))
    }

    /// transfer implementation - transfers NEO between accounts
    pub(super) fn transfer(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        self.transfer_with_vm(engine, None, args)
    }

    pub(super) fn transfer_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        let (from, to, amount, data_item) = Self::ft_parse_transfer_args(
            args,
            "transfer expects from, to, amount, data arguments",
        )?;
        Ok(vec![u8::from(self.transfer_with_vm_typed(
            engine, vm, from, to, amount, data_item,
        )?)])
    }

    pub(super) fn transfer_with_vm_typed(
        &self,
        engine: &mut ApplicationEngine,
        mut vm: Option<&mut neo_vm::ExecutionEngine>,
        from: UInt160,
        to: UInt160,
        amount: BigInt,
        data_item: StackItem,
    ) -> CoreResult<bool> {
        crate::native::security_fixes::PermissionValidator::validate_non_negative(
            &amount,
            "Transfer amount",
        )?;

        // C# parity: FungibleToken.Transfer uses engine.CallingScriptHash
        // (None never matches UInt160::zero()).
        if engine.get_calling_script_hash() != Some(from) {
            let witnessed = engine.check_witness_hash(&from)?;
            if !witnessed {
                return Ok(false);
            }
        }

        let snapshot = engine.snapshot_cache();
        let snapshot_ref = snapshot.as_ref();
        let context = engine.get_native_storage_context(&self.hash())?;
        let mut distributions: Vec<(UInt160, BigInt)> = Vec::new();

        let mut from_state_opt = self.get_account_state(snapshot_ref, &from)?;

        if amount.is_zero() {
            if let Some(mut state_from) = from_state_opt {
                self.on_balance_changing(
                    engine,
                    &from,
                    &mut state_from,
                    &BigInt::zero(),
                    &context,
                    &mut distributions,
                    true,
                )?;
            }
        } else {
            let Some(mut state_from) = from_state_opt.take() else {
                return Ok(false);
            };

            // Validate balance is sufficient
            if state_from.balance < amount {
                return Ok(false);
            }

            if from == to {
                self.on_balance_changing(
                    engine,
                    &from,
                    &mut state_from,
                    &BigInt::zero(),
                    &context,
                    &mut distributions,
                    true,
                )?;
            } else {
                let neg_amount = -amount.clone();
                self.on_balance_changing(
                    engine,
                    &from,
                    &mut state_from,
                    &neg_amount,
                    &context,
                    &mut distributions,
                    false,
                )?;

                state_from.balance = SafeArithmetic::safe_sub(&state_from.balance, &amount)?;
                if state_from.balance.is_zero() {
                    self.delete_account_state(&context, engine, &from)?;
                } else {
                    self.write_account_state(&context, engine, &from, &state_from)?;
                }

                let mut state_to = self
                    .get_account_state(engine.snapshot_cache().as_ref(), &to)?
                    .unwrap_or_default();

                self.on_balance_changing(
                    engine,
                    &to,
                    &mut state_to,
                    &amount,
                    &context,
                    &mut distributions,
                    false,
                )?;

                state_to.balance = SafeArithmetic::safe_add(&state_to.balance, &amount)?;
                self.write_account_state(&context, engine, &to, &state_to)?;
            }
        }

        // C# v3.11.2 NeoToken.PostTransferAsync order:
        // 1. Base FungibleToken.PostTransferAsync: emit Transfer notification, then invoke to.onNEP17Payment.
        self.ft_emit_transfer(engine, Some(&from), Some(&to), &amount)?;
        self.ft_invoke_nep17_payment_inline_with_vm(
            engine,
            vm.as_deref_mut(),
            &to,
            Some(&from),
            &amount,
            data_item,
        )?;
        // 2. Mint recorded GAS distributions after to.onNEP17Payment completes (with blocked redirect since Huyao).
        for (account, reward) in distributions {
            self.distribute_gas_reward_with_vm(engine, vm.as_deref_mut(), &account, &reward)?;
        }

        Ok(true)
    }

    pub(super) fn try_direct_transfer_plain_i128_inner(
        &self,
        engine: &mut ApplicationEngine,
        from: &UInt160,
        to: &UInt160,
        amount: i128,
        witness_prechecked: bool,
    ) -> CoreResult<Option<bool>> {
        if amount < 0
            || GasToken::has_watched_account()
            || engine.notifications().len().saturating_add(3)
                > crate::application_engine::MAX_NOTIFICATION_COUNT
        {
            return Ok(None);
        }
        let contract_hash = self.hash();
        if !witness_prechecked
            && engine.check_witness_hash_direct_entry(from, &contract_hash) != Some(true)
        {
            return Ok(None);
        }

        let amount_big = BigInt::from(amount);
        let from_state_opt = self.get_account_state(engine.snapshot_cache().as_ref(), from)?;
        if amount > 0
            && !from_state_opt
                .as_ref()
                .is_some_and(|state| state.balance >= amount_big)
        {
            return Ok(None);
        }

        let context = engine.get_native_storage_context(&contract_hash)?;
        let mut distributions: Vec<(UInt160, BigInt)> = Vec::new();
        if amount == 0 {
            if let Some(mut state_from) = from_state_opt {
                self.on_balance_changing(
                    engine,
                    from,
                    &mut state_from,
                    &BigInt::zero(),
                    &context,
                    &mut distributions,
                    true,
                )?;
            }
        } else {
            let mut state_from = from_state_opt.expect("from balance verified above");
            if from == to {
                self.on_balance_changing(
                    engine,
                    from,
                    &mut state_from,
                    &BigInt::zero(),
                    &context,
                    &mut distributions,
                    true,
                )?;
            } else {
                let neg_amount = -amount_big.clone();
                self.on_balance_changing(
                    engine,
                    from,
                    &mut state_from,
                    &neg_amount,
                    &context,
                    &mut distributions,
                    false,
                )?;
                state_from.balance = SafeArithmetic::safe_sub(&state_from.balance, &amount_big)?;
                if state_from.balance.is_zero() {
                    self.delete_account_state(&context, engine, from)?;
                } else {
                    self.write_account_state(&context, engine, from, &state_from)?;
                }

                let mut state_to = self
                    .get_account_state(engine.snapshot_cache().as_ref(), to)?
                    .unwrap_or_default();
                self.on_balance_changing(
                    engine,
                    to,
                    &mut state_to,
                    &amount_big,
                    &context,
                    &mut distributions,
                    false,
                )?;
                state_to.balance = SafeArithmetic::safe_add(&state_to.balance, &amount_big)?;
                self.write_account_state(&context, engine, to, &state_to)?;
            }
        }

        self.ft_emit_transfer(engine, Some(from), Some(to), &amount_big)?;
        for (account, reward) in distributions {
            self.distribute_gas_reward_with_vm(engine, None, &account, &reward)?;
        }
        Ok(Some(true))
    }

    fn distribute_gas_reward_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: Option<&mut neo_vm::ExecutionEngine>,
        account: &UInt160,
        datoshi: &BigInt,
    ) -> CoreResult<()> {
        let huyao_enabled = engine.is_hardfork_enabled(Hardfork::HfHuyao);
        let is_blocked = huyao_enabled
            && crate::native::PolicyContract::new()
                .is_blocked_snapshot(engine.snapshot_cache().as_ref(), account)?;
        let recipient = crate::native::PolicyContract::reward_recipient_with_huyao_redirect(
            huyao_enabled,
            is_blocked,
            *account,
            crate::native::TreasuryContract::new().hash(),
        );
        GasToken::new().mint_with_vm(engine, vm, &recipient, datoshi, true)
    }

    pub(super) fn delete_account_state(
        &self,
        context: &StorageContext,
        engine: &mut ApplicationEngine,
        account: &UInt160,
    ) -> CoreResult<()> {
        let key = StorageKey::create_with_uint160(Self::ID, PREFIX_ACCOUNT, account)
            .suffix()
            .to_vec();
        engine.delete_storage_item(context, &key)?;
        Ok(())
    }

    /// Writes account state to storage (C# NeoAccountState interoperable format).
    pub(super) fn write_account_state(
        &self,
        context: &StorageContext,
        engine: &mut ApplicationEngine,
        account: &UInt160,
        state: &NeoAccountState,
    ) -> CoreResult<()> {
        let key = StorageKey::create_with_uint160(Self::ID, PREFIX_ACCOUNT, account)
            .suffix()
            .to_vec();
        if state.balance.is_zero() {
            engine.delete_storage_item(context, &key)?;
        } else {
            let bytes = serialize_stack_value_native(&state.to_stack_value())?;
            engine.put_storage_item(context, &key, &bytes)?;
        }
        Ok(())
    }

    /// Mirrors C# NeoToken.DistributeGas. Updates balance height/last gas per vote and
    /// returns the unclaimed GAS in datoshi that should be minted to the account.
    pub(super) fn distribute_gas(
        &self,
        engine: &mut ApplicationEngine,
        _account: &UInt160,
        state: &mut NeoAccountState,
    ) -> CoreResult<Option<BigInt>> {
        let Some(block) = engine.persisting_block() else {
            return Ok(None);
        };
        let persisting_index = block.index();

        let snapshot = engine.snapshot_cache();
        let reward = self.calculate_bonus(snapshot.as_ref(), state, persisting_index)?;

        state.balance_height = persisting_index;
        if let Some(vote_to) = state.vote_to.as_ref() {
            let latest = self.latest_gas_per_vote(snapshot.as_ref(), vote_to);
            state.last_gas_per_vote = latest;
        }

        if reward.is_zero() {
            Ok(None)
        } else {
            Ok(Some(reward))
        }
    }

    /// Mirrors C# NeoToken.OnBalanceChanging: records any unclaimed GAS distribution
    /// to mint later in `PostTransferAsync`, persists updated height/vote reward markers,
    /// and adjusts voters count and candidate votes without issuing callbacks yet.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_balance_changing(
        &self,
        engine: &mut ApplicationEngine,
        account: &UInt160,
        state: &mut NeoAccountState,
        amount: &BigInt,
        context: &StorageContext,
        distributions: &mut Vec<(UInt160, BigInt)>,
        persist_account_state: bool,
    ) -> CoreResult<()> {
        let prev_height = state.balance_height;
        let prev_gas_per_vote = state.last_gas_per_vote.clone();
        if let Some(reward) = self.distribute_gas(engine, account, state)? {
            distributions.push((*account, reward));
        }
        if persist_account_state
            && !state.balance.is_zero()
            && (state.balance_height != prev_height || state.last_gas_per_vote != prev_gas_per_vote)
        {
            self.write_account_state(context, engine, account, state)?;
        }

        if amount.is_zero() {
            return Ok(());
        }

        let Some(vote_to) = state.vote_to.clone() else {
            return Ok(());
        };

        // Update voters count using post-callback snapshot state.
        let snapshot = engine.snapshot_cache();
        let voters_key = StorageKey::create(Self::ID, Self::PREFIX_VOTERS_COUNT);
        let current_voters = snapshot
            .as_ref()
            .try_get(&voters_key)
            .map_or_else(BigInt::zero, |item| item.to_bigint());
        let updated_voters = current_voters + amount;
        let voters_suffix = voters_key.suffix().to_vec();
        engine.put_storage_item(context, &voters_suffix, &encode_bigint(&updated_voters))?;

        // Update candidate votes using post-callback snapshot state.
        let mut candidate = self
            .get_candidate_state(snapshot.as_ref(), &vote_to)?
            .unwrap_or_default();
        candidate.votes += amount;
        self.write_candidate_state(context, engine, &vote_to, &candidate)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests;
