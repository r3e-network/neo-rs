//!
//! native_impl.rs - NativeContract trait implementation
//!
//! Migrated from `neo-core/src/smart_contract/native/neo_token/native_impl.rs`.
//! Import adaptation applied per task-120 mapping:
//!   crate::error::ToNativeError                 -> crate::error::ToNativeError
//!   crate::impl_native_contract                 -> crate::impl_native_contract
//!   crate::smart_contract::native::security_fixes -> crate::native::security_fixes
//!   crate::persistence::PersistenceDataCache               -> neo_storage::persistence::PersistenceDataCache
//!   crate::smart_contract::native::fungible_token -> crate::native::fungible_token
//!   crate::smart_contract::env_flags            -> crate::env_flags
//!   crate::hardfork::Hardfork                   -> neo_protocol::Hardfork

use super::*;
use crate::error::ToNativeError;
use crate::impl_native_contract;
use crate::native::helpers::encode_bigint;
use crate::native::security_fixes::SafeArithmetic;

impl NativeContract for NeoToken {
    impl_native_contract!(*NEO_HASH, Self::NAME, methods, events = event_descriptors);

    fn id(&self) -> i32 {
        Self::ID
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

    fn invoke_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: &mut neo_vm::ExecutionEngine,
        method: &str,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        match method {
            "transfer" => self.transfer_with_vm(engine, Some(vm), args),
            "vote" => self.vote_with_vm(engine, Some(vm), args),
            _ => self.invoke_method(engine, method, args),
        }
    }

    fn try_invoke_stack_items(
        &self,
        engine: &mut ApplicationEngine,
        method: &str,
        args: &[neo_vm::StackItem],
        _huyao_enabled: bool,
    ) -> Option<CoreResult<neo_vm::StackItem>> {
        use neo_vm::StackItem;
        match method {
            "symbol" if args.is_empty() => Some(Ok(StackItem::from_byte_string(b"NEO".as_slice()))),
            "decimals" if args.is_empty() => Some(Ok(StackItem::from_i64(0))),
            "totalSupply" if args.is_empty() => Some(Ok(StackItem::from_i64(Self::TOTAL_SUPPLY))),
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
                let bal = self.balance_of_i64_snapshot(snapshot.as_ref(), &account)?;
                Some(Ok(StackItem::from_i64(bal)))
            }
            _ => None,
        }
    }

    fn try_invoke_stack_items_with_vm(
        &self,
        engine: &mut ApplicationEngine,
        vm: &mut neo_vm::ExecutionEngine,
        method: &str,
        args: &[neo_vm::StackItem],
        huyao_enabled: bool,
    ) -> Option<CoreResult<neo_vm::StackItem>> {
        use neo_vm::StackItem;
        match method {
            "transfer" if args.len() == 4 => {
                let (
                    StackItem::ByteString(from_bytes),
                    StackItem::ByteString(to_bytes),
                    StackItem::Integer(amount_int),
                ) = (&args[0], &args[1], &args[2])
                else {
                    return None;
                };
                if from_bytes.len() != neo_primitives::UINT160_SIZE
                    || to_bytes.len() != neo_primitives::UINT160_SIZE
                {
                    return None;
                }
                let from = UInt160::from_bytes(from_bytes).ok()?;
                let to = UInt160::from_bytes(to_bytes).ok()?;
                return Some(
                    self.transfer_with_vm_typed(
                        engine,
                        Some(vm),
                        from,
                        to,
                        amount_int.to_bigint(),
                        args[3].clone(),
                    )
                    .map(StackItem::Boolean),
                );
            }
            "onNEP17Payment" if args.len() == 3 => {
                let (StackItem::ByteString(from_bytes), StackItem::Integer(amount_int)) =
                    (&args[0], &args[1])
                else {
                    return None;
                };
                if from_bytes.len() != neo_primitives::UINT160_SIZE {
                    return None;
                }
                let from = UInt160::from_bytes(from_bytes).ok()?;
                return Some(
                    self.on_nep17_payment_typed(engine, from, amount_int.to_bigint(), &args[2])
                        .map(|()| StackItem::Null),
                );
            }
            "vote" if args.len() == 2 => {
                let StackItem::ByteString(account_bytes) = &args[0] else {
                    return None;
                };
                if account_bytes.len() != neo_primitives::UINT160_SIZE {
                    return None;
                }
                let vote_to_bytes = match &args[1] {
                    StackItem::Null => None,
                    StackItem::ByteString(bytes) => Some(bytes.as_slice()),
                    _ => return None,
                };
                return Some(
                    self.vote_with_vm_typed(engine, Some(vm), account_bytes, vote_to_bytes)
                        .map(StackItem::Boolean),
                );
            }
            "getCandidates" if args.is_empty() => {
                let snapshot = engine.snapshot_cache();
                return match self.get_candidates_snapshot(snapshot.as_ref()) {
                    Ok(limited) => {
                        // Preserve BinarySerializer limits: total deserialized items
                        // within max_stack_size and every vote fits in 32 signed LE bytes.
                        if 1 + limited.len() * 3 > vm.limits().max_stack_size as usize
                            || limited.iter().any(|(_, votes)| {
                                votes.bits() > 255 && votes.to_signed_bytes_le().len() > 32
                            })
                        {
                            return None;
                        }
                        let mut items = Vec::with_capacity(limited.len());
                        for (pk, votes) in limited {
                            items.push(StackItem::from_struct(vec![
                                StackItem::from_byte_string(pk.as_bytes().to_vec()),
                                StackItem::from_int(votes),
                            ]));
                        }
                        Some(Ok(StackItem::from_array(items)))
                    }
                    Err(err) => Some(Err(err)),
                };
            }
            _ => {}
        }
        self.try_invoke_stack_items(engine, method, args, huyao_enabled)
    }

    fn is_active_with(
        &self,
        _hf_checker: &dyn Fn(Hardfork, u32) -> bool,
        _block_height: u32,
    ) -> bool {
        true
    }

    fn committee_address(
        &self,
        settings: &ProtocolSettings,
        snapshot: &neo_storage::persistence::PersistenceDataCache,
    ) -> Option<UInt160> {
        Some(NativeHelpers::committee_address(settings, Some(snapshot)))
    }

    fn supported_standards_with(
        &self,
        hf_checker: &dyn Fn(Hardfork, u32) -> bool,
        block_height: u32,
    ) -> Vec<String> {
        Self::supported_standards_metadata(hf_checker, block_height)
    }

    fn initialize(&self, engine: &mut ApplicationEngine) -> CoreResult<()> {
        let snapshot = engine.snapshot_cache();
        let committee_key = StorageKey::create(Self::ID, Self::PREFIX_COMMITTEE);
        if snapshot.as_ref().try_get(&committee_key).is_some() {
            return Ok(());
        }

        // Native contract initialization must not consume GAS. Use direct snapshot updates.
        let committee_pairs: Vec<(ECPoint, BigInt)> = engine
            .protocol_settings()
            .standby_committee
            .iter()
            .cloned()
            .map(|pk| (pk, BigInt::zero()))
            .collect();
        let committee_bytes = Self::encode_committee_with_votes(&committee_pairs)?;
        engine.set_storage(
            committee_key.clone(),
            StorageItem::from_bytes(committee_bytes),
        )?;

        let voters_key = StorageKey::create(Self::ID, Self::PREFIX_VOTERS_COUNT);
        engine.set_storage(voters_key, StorageItem::from_bytes(Vec::new()))?;

        let gas_key = StorageKey::create_with_bytes(
            Self::ID,
            Self::PREFIX_GAS_PER_BLOCK,
            &0u32.to_be_bytes(),
        );
        let initial_gas = BigInt::from(5i64 * Self::DATOSHI_FACTOR);
        engine.set_storage(
            gas_key,
            StorageItem::from_bytes(encode_bigint(&initial_gas)),
        )?;

        let register_key = StorageKey::create(Self::ID, Self::PREFIX_REGISTER_PRICE);
        let register_price = BigInt::from(Self::DEFAULT_REGISTER_PRICE);
        engine.set_storage(
            register_key,
            StorageItem::from_bytes(encode_bigint(&register_price)),
        )?;

        let validators = engine.protocol_settings().standby_validators();
        if !validators.is_empty() {
            let account = NativeHelpers::get_bft_address(&validators);
            let account_key = StorageKey::create_with_uint160(Self::ID, PREFIX_ACCOUNT, &account);
            let state = NeoAccountState {
                balance: BigInt::from(Self::TOTAL_SUPPLY),
                balance_height: 0,
                vote_to: None,
                last_gas_per_vote: BigInt::zero(),
            };
            let bytes = serialize_stack_value_native(&state.to_stack_value())?;
            engine.set_storage(account_key, StorageItem::from_bytes(bytes))?;

            // Write total supply (matches C# FungibleToken.Mint which updates TotalSupply)
            let total_supply_key =
                StorageKey::create(Self::ID, crate::native::fungible_token::PREFIX_TOTAL_SUPPLY);
            let total_supply = BigInt::from(Self::TOTAL_SUPPLY);
            engine.set_storage(
                total_supply_key,
                StorageItem::from_bytes(encode_bigint(&total_supply)),
            )?;

            // Mainnet genesis OnPersist emits this mint. The recipient is the
            // standby BFT account and the amount is the NEO total supply.
            self.ft_emit_transfer(engine, None, Some(&account), &total_supply)?;
        }

        Ok(())
    }

    /// OnPersist: Refresh committee if required.
    /// Matches C# NeoToken.OnPersistAsync.
    fn on_persist(&self, engine: &mut ApplicationEngine) -> CoreResult<()> {
        let block_index = engine.persisting_index();

        let committee_count = engine.protocol_settings().committee_members_count();
        if !Self::should_refresh_committee(block_index, committee_count) {
            return Ok(());
        }

        let profiling = crate::env_flags::persist_profile_enabled();
        let snapshot = engine.snapshot_cache();
        // NeoGo refreshes the committee in OnPersist from its RAM `newEpochCommittee`
        // cache without issuing `STStorage` point reads (notably `PREFIX_VOTERS_COUNT`).
        let _suspend_reads = snapshot.suspend_state_reads_collector();
        let old_committee_started = profiling.then(std::time::Instant::now);
        let old_committee =
            self.committee_from_cache_with_votes(snapshot.as_ref(), engine.protocol_settings())?;
        let old_committee_ms =
            old_committee_started.map_or(0.0, |started| started.elapsed().as_secs_f64() * 1_000.0);

        let compute_started = profiling.then(std::time::Instant::now);
        let new_committee =
            self.compute_committee_members(snapshot.as_ref(), engine.protocol_settings())?;
        let compute_ms =
            compute_started.map_or(0.0, |started| started.elapsed().as_secs_f64() * 1_000.0);
        if profiling {
            tracing::info!(
                target: "neo",
                block_index,
                old_committee_ms,
                compute_ms,
                candidate_count = new_committee.len(),
                "neo-token committee refresh profile"
            );
        }

        // The committee is refreshed on every refresh-height. When the decoded
        // stored vector is already identical to the recomputed one, re-encoding
        // and rewriting the storage item is a byte-for-byte no-op (and the key
        // list cannot change, so no CommitteeChanged event is emitted either).
        let committee_key = StorageKey::create(Self::ID, Self::PREFIX_COMMITTEE);
        if new_committee == old_committee && snapshot.as_ref().try_get(&committee_key).is_some() {
            return Ok(());
        }

        let context = engine.get_native_storage_context(&self.hash())?;
        let committee_bytes = Self::encode_committee_with_votes(&new_committee)?;
        let committee_suffix = committee_key.suffix().to_vec();
        engine.put_storage_item(&context, &committee_suffix, &committee_bytes)?;

        if engine.is_hardfork_enabled(neo_protocol::Hardfork::HfCockatrice) {
            let old_keys: Vec<ECPoint> = old_committee.iter().map(|(pk, _)| pk.clone()).collect();
            let new_keys: Vec<ECPoint> = new_committee.iter().map(|(pk, _)| pk.clone()).collect();
            if new_keys != old_keys {
                let old_array = StackItem::from_array(
                    old_keys
                        .iter()
                        .map(|pk| StackItem::from_byte_string(pk.as_bytes()))
                        .collect::<Vec<_>>(),
                );
                let new_array = StackItem::from_array(
                    new_keys
                        .iter()
                        .map(|pk| StackItem::from_byte_string(pk.as_bytes()))
                        .collect::<Vec<_>>(),
                );
                engine
                    .send_notification(self.hash(), "CommitteeChanged", vec![old_array, new_array])
                    .native_err()?;
            }
        }

        Ok(())
    }

    /// PostPersist: Distribute GAS rewards to committee members.
    /// Matches C# NeoToken.PostPersistAsync.
    fn post_persist(&self, engine: &mut ApplicationEngine) -> CoreResult<()> {
        let block = engine
            .persisting_block_arc()
            .ok_or_else(|| CoreError::native_contract("No persisting block available"))?;
        let profiling = crate::env_flags::persist_profile_enabled();
        let elapsed_ns = |started: Option<std::time::Instant>| {
            started.map_or(0, |value| {
                value.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
            })
        };

        let committee_count = engine.protocol_settings().committee_members_count();
        let validators_count =
            usize::try_from(engine.protocol_settings().validators_count.max(0)).unwrap_or(0);
        let snapshot = engine.snapshot_cache();

        let Some(committee_count_u32) = u32::try_from(committee_count).ok().filter(|&n| n > 0)
        else {
            return Ok(());
        };
        let reward_index = (block.index() % committee_count_u32) as usize;
        let refresh_committee = Self::should_refresh_committee(block.index(), committee_count);

        let committee_epoch = snapshot.mvcc_epoch_for_contract(Self::ID);
        let committee_started = profiling.then(std::time::Instant::now);
        let (committee_opt, reward_account) = if refresh_committee {
            let Some((committee, account)) = self
                .committee_and_reward_account_from_cache_with_epoch(
                    snapshot.as_ref(),
                    engine.protocol_settings(),
                    reward_index,
                    committee_epoch,
                )?
            else {
                return Err(CoreError::native_contract("Committee cache is missing"));
            };
            (Some(committee), account)
        } else {
            let Some(account) = self.committee_reward_account_from_cache_with_epoch(
                snapshot.as_ref(),
                engine.protocol_settings(),
                reward_index,
                committee_epoch,
            )?
            else {
                return Err(CoreError::native_contract("Committee cache is missing"));
            };
            (None, account)
        };
        let committee_ns = elapsed_ns(committee_started);

        let gas_started = profiling.then(std::time::Instant::now);
        // In C# `NativeContract.Contracts`, `Ledger.PostPersist` runs before
        // `NeoToken.PostPersist` and writes `PersistingBlock.Index` to
        // `CurrentIndex`, so `NeoToken.GetGasPerBlock` reads
        // `Ledger.CurrentIndex + 1 == block.index() + 1` (picking up same-block
        // `SetGasPerBlock` records stored at `index + 1` without falling back
        // to the genesis 5 GAS record when `PREFIX_CURRENT_BLOCK` is absent).
        let gas_per_block = self.get_gas_per_block_for_block(
            snapshot.as_ref(),
            &block,
            block.index().saturating_add(1),
        );
        let gas_ns = elapsed_ns(gas_started);

        // Use fast checked i128 path when `gas_per_block` fits (all practical blocks).
        let mint_started = profiling.then(std::time::Instant::now);
        let committee_reward_i128 = gas_per_block
            .to_i128()
            .and_then(|gas| gas.checked_mul(i128::from(Self::COMMITTEE_REWARD_RATIO)))
            .map(|scaled| scaled / 100i128);
        if let Some(reward) = committee_reward_i128 {
            if reward != 0 {
                let gas = GasToken::new();
                if !gas.try_mint_plain_i128(engine, gas.hash(), &reward_account, reward)? {
                    gas.mint(engine, &reward_account, &BigInt::from(reward), false)?;
                }
            }
        } else {
            let scaled = SafeArithmetic::safe_mul(
                &gas_per_block,
                &BigInt::from(Self::COMMITTEE_REWARD_RATIO),
            )?;
            let committee_reward = SafeArithmetic::safe_div(&scaled, &BigInt::from(100i64))?;
            if !committee_reward.is_zero() {
                GasToken::new().mint(engine, &reward_account, &committee_reward, false)?;
            }
        }
        let mint_ns = elapsed_ns(mint_started);
        let voter_started = profiling.then(std::time::Instant::now);

        if let Some(committee) = committee_opt {
            let m = i64::try_from(committee_count)
                .map_err(|_| CoreError::native_contract("Committee count exceeds i64 capacity"))?;
            let n = i64::try_from(validators_count)
                .map_err(|_| CoreError::native_contract("Validators count exceeds i64 capacity"))?;

            // Use safe arithmetic for reward calculation
            let mut voter_reward_each =
                SafeArithmetic::safe_mul(&gas_per_block, &BigInt::from(Self::VOTER_REWARD_RATIO))?;
            voter_reward_each =
                SafeArithmetic::safe_mul(&voter_reward_each, &BigInt::from(Self::DATOSHI_FACTOR))?;
            voter_reward_each = SafeArithmetic::safe_mul(&voter_reward_each, &BigInt::from(m))?;
            voter_reward_each = SafeArithmetic::safe_div(&voter_reward_each, &BigInt::from(m + n))?;
            voter_reward_each =
                SafeArithmetic::safe_div(&voter_reward_each, &BigInt::from(100i64))?;

            let context = engine.get_native_storage_context(&self.hash())?;

            // C# v3.10.1 (HF_Gorgon): use each committee member's *current*
            // registered vote count from candidate storage instead of the
            // (possibly stale) committee cache copy.
            // NeoGo sets `cache.votesChanged = true` at the top of `ModifyAccountVotes`
            // (before checking `acc.VoteTo != nil`), so any NEO transfer or candidate
            // mutation in the block triggers `PREFIX_CANDIDATE` storage reads on
            // `HF_Gorgon` committee-update heights (`h % 21 == 0`).
            let gorgon_enabled = engine.is_hardfork_enabled(Hardfork::HfGorgon);
            let votes_mutated_in_block = gorgon_enabled
                && (snapshot.has_pending_write_with_prefix(Self::ID, Self::PREFIX_CANDIDATE)
                    || snapshot.has_pending_write_with_prefix(Self::ID, PREFIX_ACCOUNT));
            let _suspend_gorgon_reads = (gorgon_enabled && !votes_mutated_in_block)
                .then(|| snapshot.suspend_state_reads_collector());

            for (idx, (pubkey, cached_votes)) in committee.iter().enumerate() {
                // Validate votes
                let votes = if gorgon_enabled {
                    match self.get_candidate_state(snapshot.as_ref(), pubkey) {
                        Ok(Some(state)) if state.registered => state.votes,
                        _ => BigInt::zero(),
                    }
                } else {
                    cached_votes.clone()
                };
                if votes.is_zero() || votes.is_negative() {
                    continue;
                }

                let factor = if idx < validators_count { 2i64 } else { 1i64 };

                // Use safe arithmetic
                let mut voter_sum_reward_per_neo =
                    SafeArithmetic::safe_mul(&BigInt::from(factor), &voter_reward_each)?;
                voter_sum_reward_per_neo =
                    SafeArithmetic::safe_div(&voter_sum_reward_per_neo, &votes)?;

                let reward_key = StorageKey::create_with_bytes(
                    Self::ID,
                    Self::PREFIX_VOTER_REWARD_PER_COMMITTEE,
                    pubkey.as_bytes(),
                );
                let current_reward = snapshot
                    .as_ref()
                    .try_get(&reward_key)
                    .map_or_else(BigInt::zero, |item| item.to_bigint());

                // Use safe arithmetic
                let updated = SafeArithmetic::safe_add(&current_reward, &voter_sum_reward_per_neo)?;

                engine.put_storage_item(&context, reward_key.suffix(), &encode_bigint(&updated))?;
            }
        }

        if profiling {
            eprintln!(
                "neo-post-persist-profile height={} committee_ns={committee_ns} gas_ns={gas_ns} mint_ns={mint_ns} voter_ns={}",
                block.index(),
                elapsed_ns(voter_started)
            );
        }
        Ok(())
    }
}

impl FungibleToken for NeoToken {
    fn ft_symbol(&self) -> &str {
        Self::SYMBOL
    }

    fn ft_decimals(&self) -> u8 {
        Self::DECIMALS
    }

    fn ft_total_supply(&self, _engine: &ApplicationEngine) -> CoreResult<BigInt> {
        Ok(BigInt::from(Self::TOTAL_SUPPLY))
    }

    fn ft_balance_of(&self, engine: &ApplicationEngine, account: &UInt160) -> CoreResult<BigInt> {
        let snapshot = engine.snapshot_cache();
        self.balance_of_snapshot(snapshot.as_ref(), account)
    }
}
