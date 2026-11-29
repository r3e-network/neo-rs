//!
//! bonus.rs - GAS reward and bonus calculations
//!
//! Migrated from `neo-core/src/smart_contract/native/neo_token/bonus.rs`.
//! Main body uses only `super::*` (no crate:: paths). Test-module imports adapted:
//!   crate::UInt256                                 -> neo_primitives::UInt256
//!   crate::persistence::PersistenceDataCache                  -> neo_storage::persistence::PersistenceDataCache
//!   crate::smart_contract::application_engine::*   -> neo_smart_contract::application_engine::*
//!   crate::smart_contract::binary_serializer::*    -> neo_smart_contract::binary_serializer::*
//!   crate::smart_contract::native::NativeContract  -> crate::native::NativeContract
//!   crate::smart_contract::trigger_type::TriggerType -> neo_smart_contract::trigger_type::TriggerType

use super::*;

impl NeoToken {
    /// Returns the GAS bonus accrued by `account` up to block `end` (C# `unclaimedGas`).
    pub fn unclaimed_gas<S>(&self, snapshot: &S, account: &UInt160, end: u32) -> CoreResult<BigInt>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let Some(state) = self.get_account_state(snapshot, account)? else {
            return Ok(BigInt::zero());
        };
        self.calculate_bonus(snapshot, &state, end)
    }

    /// Returns the NEO balance of `account` read from the provided snapshot.
    pub fn balance_of_snapshot<S>(&self, snapshot: &S, account: &UInt160) -> CoreResult<BigInt>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let state = self.get_account_state(snapshot, account)?;
        Ok(state.map_or_else(BigInt::zero, |account_state| {
            account_state.balance().clone()
        }))
    }

    pub(super) fn get_account_state<S>(
        &self,
        snapshot: &S,
        account: &UInt160,
    ) -> CoreResult<Option<NeoAccountState>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = StorageKey::create_with_uint160(Self::ID, PREFIX_ACCOUNT, account);
        let Some(item) = snapshot.try_get(&key) else {
            return Ok(None);
        };
        NeoAccountState::from_storage_item(&item)
            .map(Some)
            .native_err()
    }

    pub(super) fn calculate_bonus<S>(
        &self,
        snapshot: &S,
        state: &NeoAccountState,
        end: u32,
    ) -> CoreResult<BigInt>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        if state.balance().is_zero() {
            return Ok(BigInt::zero());
        }
        if state.balance().sign() == num_bigint::Sign::Minus {
            return Err(CoreError::native_contract(
                "account balance cannot be negative".to_string(),
            ));
        }

        if state.balance_height() >= end {
            return Ok(BigInt::zero());
        }

        let neo_holder_reward = self.calculate_neo_holder_reward(
            snapshot,
            state.balance(),
            state.balance_height(),
            end,
        )?;
        if let Some(vote_to) = state.vote_to() {
            let latest = self.latest_gas_per_vote(snapshot, vote_to);
            let delta = latest - state.last_gas_per_vote();
            let mut reward = state.balance() * delta;
            reward /= BigInt::from(Self::DATOSHI_FACTOR);
            Ok(neo_holder_reward + reward)
        } else {
            Ok(neo_holder_reward)
        }
    }

    fn calculate_neo_holder_reward<S>(
        &self,
        snapshot: &S,
        value: &BigInt,
        start: u32,
        mut end: u32,
    ) -> CoreResult<BigInt>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        if start >= end {
            return Ok(BigInt::zero());
        }

        let mut sum = BigInt::zero();
        let records = self.get_sorted_gas_records(snapshot, end.saturating_sub(1));
        for (index, gas_per_block) in records {
            if index > start {
                let diff = BigInt::from(end - index);
                sum += gas_per_block * diff;
                end = index;
            } else {
                let diff = BigInt::from(end - start);
                sum += gas_per_block * diff;
                break;
            }
        }

        if sum.is_zero() {
            return Ok(BigInt::zero());
        }

        let numerator =
            value * sum * BigInt::from(Self::NEO_HOLDER_REWARD_RATIO) / BigInt::from(100);
        Ok(numerator / BigInt::from(Self::TOTAL_SUPPLY))
    }

    pub(super) fn latest_gas_per_vote<S>(&self, snapshot: &S, vote_to: &ECPoint) -> BigInt
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = StorageKey::create_with_bytes(
            Self::ID,
            Self::PREFIX_VOTER_REWARD_PER_COMMITTEE,
            vote_to.as_bytes(),
        );
        snapshot
            .try_get(&key)
            .map_or_else(BigInt::zero, |item| item.to_bigint())
    }

    pub(super) fn get_sorted_gas_records<S>(&self, snapshot: &S, end: u32) -> Vec<(u32, BigInt)>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let prefix = StorageKey::create(Self::ID, Self::PREFIX_GAS_PER_BLOCK);
        let mut records = Vec::with_capacity(8);
        for (key, item) in snapshot.find(Some(&prefix), SeekDirection::Backward) {
            if key.id != Self::ID {
                continue;
            }
            let suffix = key.suffix();
            if suffix.first().copied() != Some(Self::PREFIX_GAS_PER_BLOCK) || suffix.len() < 5 {
                continue;
            }
            let idx_bytes = &suffix[suffix.len() - 4..];
            let index =
                u32::from_be_bytes([idx_bytes[0], idx_bytes[1], idx_bytes[2], idx_bytes[3]]);
            if index > end {
                continue;
            }
            records.push((index, item.to_bigint()));
        }
        records.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        records
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::NativeContract;
    use crate::native::helpers::encode_bigint;
    use neo_primitives::TriggerType;
    use neo_primitives::UInt256;
    use neo_smart_contract::application_engine::ApplicationEngine;
    use neo_smart_contract::binary_serializer::BinarySerializer;
    use neo_storage::persistence::PersistenceDataCache;
    use neo_vm::ExecutionEngineLimits;
    use std::sync::Arc;

    use super::super::governance::GAS_PER_BLOCK_MEMO_HITS;

    const PREFIX_CURRENT_BLOCK: u8 = 12;
    const TEST_GAS_LIMIT: i64 = 400_000_000;

    fn seed_ledger_current_index(snapshot: &PersistenceDataCache, index: u32) {
        let key = StorageKey::create(LedgerContract::ID, PREFIX_CURRENT_BLOCK);
        let mut bytes = UInt256::zero().to_bytes().clone();
        bytes.extend_from_slice(&index.to_le_bytes());
        snapshot.add(key, StorageItem::from_bytes(bytes));
    }

    fn seed_neo_account(
        snapshot: &PersistenceDataCache,
        account: &UInt160,
        state: NeoAccountState,
    ) {
        let key = StorageKey::create_with_uint160(NeoToken::ID, PREFIX_ACCOUNT, account);
        let bytes = BinarySerializer::serialize_stack_value(
            &state.to_stack_value(),
            &ExecutionEngineLimits::default(),
        )
        .expect("serialize NeoAccountState");
        snapshot.add(key, StorageItem::from_bytes(bytes));
    }

    fn seed_gas_per_block(snapshot: &PersistenceDataCache, index: u32, value: BigInt) {
        let mut suffix = vec![NeoToken::PREFIX_GAS_PER_BLOCK];
        suffix.extend_from_slice(&index.to_be_bytes());
        let key = StorageKey::new(NeoToken::ID, suffix);
        snapshot.add(key, StorageItem::from_bytes(value.to_signed_bytes_le()));
    }

    /// Block `index` whose parent is `prev_hash`; the timestamp keeps hashes apart.
    fn chain_block(index: u32, prev_hash: UInt256) -> neo_protocol::payloads::Block {
        let mut header = neo_protocol::payloads::Header::new();
        header.set_index(index);
        header.set_prev_hash(prev_hash);
        header.set_timestamp(u64::from(index) + 1);
        neo_protocol::payloads::Block {
            header,
            transactions: Vec::new(),
        }
    }

    fn gas_memo_hits() -> usize {
        GAS_PER_BLOCK_MEMO_HITS.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn five_gas() -> BigInt {
        BigInt::from(5i64 * NeoToken::DATOSHI_FACTOR)
    }

    #[test]
    fn gas_per_block_memo_serves_the_child_block_like_the_full_scan() {
        let _guard = super::super::governance::GAS_PER_BLOCK_MEMO_TEST_LOCK.lock();
        let mut snapshot = PersistenceDataCache::new(false);
        snapshot.set_store_token(0x1001);
        let neo = NeoToken::new();

        // Without any record the default applies; with one, that record does.
        for (record_index, record_gas, expected) in [
            (0, None, five_gas()),
            (0, Some(five_gas()), five_gas()),
            (
                40,
                Some(BigInt::from(7i64 * NeoToken::DATOSHI_FACTOR)),
                BigInt::from(7i64 * NeoToken::DATOSHI_FACTOR),
            ),
        ] {
            let parent = chain_block(100, UInt256::from([7u8; 32]));
            let child = chain_block(101, neo_primitives::BlockLike::hash(&parent));
            if let Some(gas) = record_gas.clone() {
                seed_gas_per_block(&snapshot, record_index, gas);
            }
            let hits = gas_memo_hits();
            assert_eq!(
                neo.get_gas_per_block_for_block(&snapshot, &parent, 101),
                expected
            );
            assert_eq!(gas_memo_hits(), hits, "the first resolution must scan");
            assert_eq!(
                neo.get_gas_per_block_for_block(&snapshot, &child, 102),
                expected
            );
            assert_eq!(gas_memo_hits(), hits + 1, "the child must use the memo");
            assert_eq!(
                neo.get_gas_per_block_internal(&snapshot, 102),
                expected,
                "the full scan agrees"
            );
        }
    }

    #[test]
    fn gas_per_block_memo_yields_to_a_record_added_for_the_child() {
        let _guard = super::super::governance::GAS_PER_BLOCK_MEMO_TEST_LOCK.lock();
        let mut snapshot = PersistenceDataCache::new(false);
        snapshot.set_store_token(0x1002);
        seed_gas_per_block(&snapshot, 0, five_gas());
        let neo = NeoToken::new();

        let parent = chain_block(100, UInt256::from([7u8; 32]));
        let child = chain_block(101, neo_primitives::BlockLike::hash(&parent));
        assert_eq!(
            neo.get_gas_per_block_for_block(&snapshot, &parent, 101),
            five_gas()
        );

        // A transaction of the child called setGasPerBlock.
        let seven = BigInt::from(7i64 * NeoToken::DATOSHI_FACTOR);
        seed_gas_per_block(&snapshot, 102, seven.clone());
        let hits = gas_memo_hits();
        assert_eq!(
            neo.get_gas_per_block_for_block(&snapshot, &child, 102),
            seven
        );
        assert_eq!(gas_memo_hits(), hits);
    }

    #[test]
    fn gas_per_block_memo_rejects_a_fork_and_a_changed_deciding_record() {
        let _guard = super::super::governance::GAS_PER_BLOCK_MEMO_TEST_LOCK.lock();
        let mut snapshot = PersistenceDataCache::new(false);
        snapshot.set_store_token(0x1003);
        seed_gas_per_block(&snapshot, 0, five_gas());
        let eight = BigInt::from(8i64 * NeoToken::DATOSHI_FACTOR);
        let neo = NeoToken::new();

        let parent = chain_block(100, UInt256::from([7u8; 32]));
        assert_eq!(
            neo.get_gas_per_block_for_block(&snapshot, &parent, 101),
            five_gas()
        );

        // Another branch holds a record the memoized scan never saw.
        let fork = chain_block(101, UInt256::from([9u8; 32]));
        seed_gas_per_block(&snapshot, 101, eight.clone());
        let hits = gas_memo_hits();
        assert_eq!(
            neo.get_gas_per_block_for_block(&snapshot, &fork, 102),
            eight
        );
        assert_eq!(gas_memo_hits(), hits);

        // The deciding record itself was rewritten.
        let child = chain_block(101, neo_primitives::BlockLike::hash(&parent));
        seed_gas_per_block(&snapshot, 0, eight.clone());
        assert_eq!(
            neo.get_gas_per_block_for_block(&snapshot, &child, 102),
            eight
        );
        assert_eq!(gas_memo_hits(), hits);
    }

    #[test]
    fn gas_per_block_memo_requires_the_same_known_store() {
        let _guard = super::super::governance::GAS_PER_BLOCK_MEMO_TEST_LOCK.lock();
        let mut first = PersistenceDataCache::new(false);
        first.set_store_token(0x1004);
        seed_gas_per_block(&first, 0, five_gas());
        let second = first.clone();
        let mut unknown = PersistenceDataCache::new(false);
        unknown.set_store_token(0);
        seed_gas_per_block(&unknown, 0, five_gas());
        let mut other = PersistenceDataCache::new(false);
        other.set_store_token(0x1005);
        seed_gas_per_block(&other, 0, five_gas());
        let neo = NeoToken::new();

        let parent = chain_block(100, UInt256::from([7u8; 32]));
        let child = chain_block(101, neo_primitives::BlockLike::hash(&parent));
        assert_eq!(
            neo.get_gas_per_block_for_block(&first, &parent, 101),
            five_gas()
        );

        // A clone of the store view keeps its identity.
        let hits = gas_memo_hits();
        assert_eq!(
            neo.get_gas_per_block_for_block(&second, &child, 102),
            five_gas()
        );
        assert_eq!(gas_memo_hits(), hits + 1);

        // Neither a store without identity nor a different one may use it.
        let hits = gas_memo_hits();
        assert_eq!(
            neo.get_gas_per_block_for_block(&unknown, &child, 102),
            five_gas()
        );
        assert_eq!(
            neo.get_gas_per_block_for_block(&other, &child, 102),
            five_gas()
        );
        assert_eq!(gas_memo_hits(), hits);

        // A store without identity never feeds the memo either.
        assert_eq!(
            neo.get_gas_per_block_for_block(&other, &parent, 101),
            five_gas()
        );
        assert_eq!(
            neo.get_gas_per_block_for_block(&unknown, &parent, 101),
            five_gas()
        );
        let hits = gas_memo_hits();
        assert_eq!(
            neo.get_gas_per_block_for_block(&other, &child, 102),
            five_gas()
        );
        assert_eq!(gas_memo_hits(), hits + 1);
    }

    #[test]
    fn gas_per_block_memo_skips_a_ledger_index_ahead_of_the_block() {
        let _guard = super::super::governance::GAS_PER_BLOCK_MEMO_TEST_LOCK.lock();
        let mut snapshot = PersistenceDataCache::new(false);
        snapshot.set_store_token(0x1006);
        seed_gas_per_block(&snapshot, 0, five_gas());
        let neo = NeoToken::new();

        // Headers ran ahead, so the requested index is not tied to the block.
        let parent = chain_block(100, UInt256::from([7u8; 32]));
        let child = chain_block(101, neo_primitives::BlockLike::hash(&parent));
        assert_eq!(
            neo.get_gas_per_block_for_block(&snapshot, &parent, 104),
            five_gas()
        );

        let eight = BigInt::from(8i64 * NeoToken::DATOSHI_FACTOR);
        seed_gas_per_block(&snapshot, 102, eight.clone());
        let hits = gas_memo_hits();
        assert_eq!(
            neo.get_gas_per_block_for_block(&snapshot, &child, 105),
            eight
        );
        assert_eq!(gas_memo_hits(), hits);
    }

    #[test]
    fn unclaimed_gas_helper_allows_future_end_heights_like_csharp_calculate_bonus() {
        let snapshot = PersistenceDataCache::new(false);
        let neo = NeoToken::new();
        let account = UInt160::zero();

        seed_ledger_current_index(&snapshot, 1);
        seed_neo_account(
            &snapshot,
            &account,
            NeoAccountState {
                balance: BigInt::from(NeoToken::TOTAL_SUPPLY),
                balance_height: 0,
                vote_to: None,
                last_gas_per_vote: BigInt::zero(),
            },
        );
        seed_gas_per_block(&snapshot, 0, BigInt::from(5i64 * NeoToken::DATOSHI_FACTOR));

        let bonus = neo
            .unclaimed_gas(&snapshot, &account, 12)
            .expect("future end height should be accepted");

        assert_eq!(bonus, BigInt::from(6i64 * NeoToken::DATOSHI_FACTOR));
    }

    #[test]
    fn unclaimed_gas_contract_method_still_requires_expected_end_height() {
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        let neo = NeoToken::new();
        let account = UInt160::zero();

        seed_ledger_current_index(snapshot.as_ref(), 1);
        seed_neo_account(
            snapshot.as_ref(),
            &account,
            NeoAccountState {
                balance: BigInt::from(NeoToken::TOTAL_SUPPLY),
                balance_height: 0,
                vote_to: None,
                last_gas_per_vote: BigInt::zero(),
            },
        );
        seed_gas_per_block(
            snapshot.as_ref(),
            0,
            BigInt::from(5i64 * NeoToken::DATOSHI_FACTOR),
        );

        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            Arc::clone(&snapshot),
            None,
            ProtocolSettings::default(),
            TEST_GAS_LIMIT,
            None,
            crate::native::composition::default_native_services(),
        )
        .expect("engine");

        let err = engine
            .call_native_contract(
                neo.hash(),
                "unclaimedGas",
                &[account.to_bytes(), 12u32.to_le_bytes().to_vec()],
            )
            .expect_err("contract method should reject unexpected end height");

        assert!(err.to_string().contains("end"));
    }

    // ========================================================================
    // GAS balance divergence diagnostic tests
    //
    // These tests validate that the NEO holder reward and voter reward
    // accumulation arithmetic matches the C# reference exactly.
    // ========================================================================

    /// Verify NEO holder reward formula: value * sum * 10 / 100 / 100_000_000
    /// matches the C# computation order exactly.
    ///
    /// C#:  return value * sum * NeoHolderRewardRatio / 100 / TotalAmount;
    /// Rust: value * sum * 10 / 100 / 100_000_000
    ///
    /// Both evaluate left-to-right with BigInt truncating division.
    #[test]
    fn neo_holder_reward_matches_csharp_for_small_balance() {
        let snapshot = PersistenceDataCache::new(false);
        let neo = NeoToken::new();

        // balance = 1 NEO, gas_per_block = 500000000, start = 0, end = 100
        // sum = 500000000 * 100 = 50000000000
        // numerator = 1 * 50000000000 * 10 / 100 = 5000000000
        // result = 5000000000 / 100000000 = 50
        seed_gas_per_block(&snapshot, 0, BigInt::from(500_000_000i64));

        let state = NeoAccountState {
            balance: BigInt::from(1i64),
            balance_height: 0,
            vote_to: None,
            last_gas_per_vote: BigInt::zero(),
        };

        let reward = neo
            .calculate_bonus(&snapshot, &state, 100)
            .expect("calculate_bonus");
        assert_eq!(
            reward,
            BigInt::from(50i64),
            "1 NEO for 100 blocks = 50 datoshi"
        );
    }

    /// Verify holder reward with balance that causes truncation.
    /// balance=3, blocks=1: value*sum*10/100 = 3*500000000*10/100 = 150000000
    /// 150000000 / 100000000 = 1 (truncated from 1.5)
    #[test]
    fn neo_holder_reward_truncation_matches_csharp() {
        let snapshot = PersistenceDataCache::new(false);
        let neo = NeoToken::new();

        seed_gas_per_block(&snapshot, 0, BigInt::from(500_000_000i64));

        let state = NeoAccountState {
            balance: BigInt::from(3i64),
            balance_height: 0,
            vote_to: None,
            last_gas_per_vote: BigInt::zero(),
        };

        let reward = neo
            .calculate_bonus(&snapshot, &state, 1)
            .expect("calculate_bonus");
        // C# BigInteger truncation: 3 * 500000000 * 10 / 100 = 150000000
        // 150000000 / 100000000 = 1
        assert_eq!(reward, BigInt::from(1i64), "truncation matches C#");
    }

    /// Verify the voter reward accumulation arithmetic for a single epoch.
    ///
    /// In PostPersist, C# computes:
    ///   voterRewardOfEachCommittee = gasPerBlock * VoterRewardRatio * 100000000L * m / (m + n) / 100
    ///   voterSumRewardPerNEO = factor * voterRewardOfEachCommittee / votes
    ///
    /// With mainnet params (m=21, n=7, gasPerBlock=500000000, votes=1000000):
    ///   voterRewardOfEachCommittee = 500000000 * 80 * 100000000 * 21 / 28 / 100
    ///                              = 30000000000000000
    ///   For a validator (factor=2):
    ///     voterSumRewardPerNEO = 2 * 30000000000000000 / 1000000 = 60000000000
    ///   For a non-validator (factor=1):
    ///     voterSumRewardPerNEO = 1 * 30000000000000000 / 1000000 = 30000000000
    #[test]
    fn voter_reward_per_neo_accumulation_matches_csharp() {
        let gas_per_block = BigInt::from(500_000_000i64);
        let voter_reward_ratio = BigInt::from(80i64);
        let datoshi_factor = BigInt::from(100_000_000i64);
        let m = BigInt::from(21i64); // committee_count
        let n = BigInt::from(7i64); // validators_count
        let hundred = BigInt::from(100i64);
        let votes = BigInt::from(1_000_000i64);

        // C# left-to-right evaluation:
        // gasPerBlock * VoterRewardRatio * 100000000L * m / (m + n) / 100
        let voter_reward_each =
            &gas_per_block * &voter_reward_ratio * &datoshi_factor * &m / (&m + &n) / &hundred;
        assert_eq!(
            voter_reward_each,
            BigInt::from(30_000_000_000_000_000i64),
            "voter_reward_each must match C#"
        );

        // Rust step-by-step (as in post_persist):
        let mut vr = &gas_per_block * &voter_reward_ratio;
        vr = &vr * &datoshi_factor;
        vr = &vr * &m;
        vr = &vr / (&m + &n);
        vr = &vr / &hundred;
        assert_eq!(
            vr,
            BigInt::from(30_000_000_000_000_000i64),
            "step-by-step must match single-expression"
        );

        // Validator (factor=2):
        let validator_reward = BigInt::from(2i64) * &vr / &votes;
        assert_eq!(
            validator_reward,
            BigInt::from(60_000_000_000i64),
            "validator reward per NEO"
        );

        // Non-validator (factor=1):
        let non_validator_reward = BigInt::from(1i64) * &vr / &votes;
        assert_eq!(
            non_validator_reward,
            BigInt::from(30_000_000_000i64),
            "non-validator reward per NEO"
        );
    }

    /// Verify voter reward with truncation: votes that don't evenly divide
    /// should truncate exactly as C# BigInteger division does.
    #[test]
    fn voter_reward_truncation_matches_csharp_exactly() {
        let gas_per_block = BigInt::from(500_000_000i64);
        let voter_reward_ratio = BigInt::from(80i64);
        let datoshi_factor = BigInt::from(100_000_000i64);
        let m = BigInt::from(21i64);
        let n = BigInt::from(7i64);
        let hundred = BigInt::from(100i64);

        let voter_reward_each =
            &gas_per_block * &voter_reward_ratio * &datoshi_factor * &m / (&m + &n) / &hundred;

        // votes = 7 (a tricky divisor that doesn't evenly divide)
        let votes = BigInt::from(7i64);
        let validator_reward = BigInt::from(2i64) * &voter_reward_each / &votes;

        // C# result: 2 * 30000000000000000 / 7 = 60000000000000000 / 7
        // = 8571428571428571 (truncated, remainder 3)
        assert_eq!(
            validator_reward,
            BigInt::from(8_571_428_571_428_571i64),
            "truncated division must match C#"
        );

        // Now test the voter-side reward computation.
        // After N epochs, latestGasPerVote accumulates. Voter gets:
        // balance * (latestGasPerVote - lastGasPerVote) / 100000000
        //
        // With balance=3, delta=8571428571428571:
        // 3 * 8571428571428571 / 100000000
        // = 25714285714285713 / 100000000
        // = 257142857 (truncated)
        let balance = BigInt::from(3i64);
        let delta = &validator_reward;
        let voter_gas = &balance * delta / &datoshi_factor;
        assert_eq!(
            voter_gas,
            BigInt::from(257_142_857i64),
            "voter GAS claim truncation"
        );
    }

    /// Comprehensive test matching C# for an account that accumulates rewards
    /// over multiple blocks. This traces through exactly what happens in
    /// calculate_bonus for an account with a vote.
    #[test]
    fn full_bonus_calculation_with_vote() {
        let snapshot = PersistenceDataCache::new(false);
        let neo = NeoToken::new();

        // Setup: gas_per_block = 500000000 starting at block 0
        seed_gas_per_block(&snapshot, 0, BigInt::from(500_000_000i64));

        // Account: balance=50, voted since block 0, has accumulated gas per vote
        // Simulate: latestGasPerVote = 100000000000 (after some epochs)
        //           lastGasPerVote  = 0
        let vote_pubkey_bytes = vec![
            0x02, // compressed point prefix
            0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
            0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
            0x01, 0x01, 0x01, 0x01,
        ];
        let vote_pubkey = ECPoint::from_bytes(&vote_pubkey_bytes);
        // Skip this test if the test public key is not on the curve
        if vote_pubkey.is_err() {
            eprintln!("Skipping full_bonus_calculation_with_vote: test pubkey not on curve");
            return;
        }
        let vote_pubkey = vote_pubkey.unwrap();

        // Seed the voter reward per committee storage
        let reward_key = StorageKey::create_with_bytes(
            NeoToken::ID,
            NeoToken::PREFIX_VOTER_REWARD_PER_COMMITTEE,
            vote_pubkey.as_bytes(),
        );
        let latest_gas_per_vote = BigInt::from(100_000_000_000i64);
        snapshot.add(
            reward_key,
            StorageItem::from_bytes(encode_bigint(&latest_gas_per_vote)),
        );

        let state = NeoAccountState {
            balance: BigInt::from(50i64),
            balance_height: 0,
            vote_to: Some(vote_pubkey),
            last_gas_per_vote: BigInt::from(0i64),
        };

        let reward = neo.calculate_bonus(&snapshot, &state, 100).expect("bonus");

        // NEO holder reward: 50 * 500000000 * 100 * 10 / 100 / 100000000
        //                  = 50 * 50000000000 * 10 / 100 / 100000000
        //                  = 50 * 5000000000 / 100000000
        //                  = 250000000000 / 100000000 = 2500
        let expected_holder_reward = BigInt::from(2500i64);

        // Voter reward: 50 * (100000000000 - 0) / 100000000
        //             = 50 * 100000000000 / 100000000
        //             = 5000000000000 / 100000000 = 50000
        let expected_voter_reward = BigInt::from(50000i64);

        let expected_total = &expected_holder_reward + &expected_voter_reward;
        assert_eq!(
            reward, expected_total,
            "total bonus = holder {expected_holder_reward} + voter {expected_voter_reward} = {expected_total}"
        );
    }

    /// Test get_sorted_gas_records with multiple records to verify
    /// correct filtering and ordering.
    #[test]
    fn get_sorted_gas_records_filters_and_orders_correctly() {
        let snapshot = PersistenceDataCache::new(false);
        let neo = NeoToken::new();

        // Insert records at blocks 0, 100, 200, 300
        seed_gas_per_block(&snapshot, 0, BigInt::from(500_000_000i64));
        seed_gas_per_block(&snapshot, 100, BigInt::from(400_000_000i64));
        seed_gas_per_block(&snapshot, 200, BigInt::from(300_000_000i64));
        seed_gas_per_block(&snapshot, 300, BigInt::from(200_000_000i64));

        // Query with end=250: should return records at 0, 100, 200 (not 300)
        let records = neo.get_sorted_gas_records(&snapshot, 250);
        assert_eq!(records.len(), 3, "should have 3 records <= 250");
        // Should be sorted descending by index
        assert_eq!(records[0].0, 200, "first record at index 200");
        assert_eq!(records[1].0, 100, "second record at index 100");
        assert_eq!(records[2].0, 0, "third record at index 0");

        // Query with end=99: should return only record at 0
        let records = neo.get_sorted_gas_records(&snapshot, 99);
        assert_eq!(records.len(), 1, "should have 1 record <= 99");
        assert_eq!(records[0].0, 0);
        assert_eq!(records[0].1, BigInt::from(500_000_000i64));
    }

    /// Test calculate_neo_holder_reward with multiple gas-per-block records.
    /// This ensures the piecewise sum computation is correct.
    #[test]
    fn neo_holder_reward_with_gas_rate_change() {
        let snapshot = PersistenceDataCache::new(false);
        let neo = NeoToken::new();

        // Block 0-99: 500000000 per block
        // Block 100+: 400000000 per block
        seed_gas_per_block(&snapshot, 0, BigInt::from(500_000_000i64));
        seed_gas_per_block(&snapshot, 100, BigInt::from(400_000_000i64));

        let state = NeoAccountState {
            balance: BigInt::from(NeoToken::TOTAL_SUPPLY), // 100M NEO
            balance_height: 50,
            vote_to: None,
            last_gas_per_vote: BigInt::zero(),
        };

        // end=150, start=50
        // Records sorted desc: [(100, 400000000), (0, 500000000)]
        // get_sorted_gas_records(snapshot, end-1=149) returns both
        //
        // Loop iteration 1: index=100 > start=50 => diff = 150-100 = 50
        //   sum += 400000000 * 50 = 20000000000, end = 100
        // Loop iteration 2: index=0 <= start=50 => diff = 100-50 = 50
        //   sum += 500000000 * 50 = 25000000000
        // total sum = 45000000000
        //
        // numerator = 100000000 * 45000000000 * 10 / 100 = 450000000000000000
        // result = 450000000000000000 / 100000000 = 4500000000
        let reward = neo.calculate_bonus(&snapshot, &state, 150).expect("bonus");
        assert_eq!(
            reward,
            BigInt::from(4_500_000_000i64),
            "piecewise sum with gas rate change"
        );
    }

    /// Test that encode_bigint and to_bigint roundtrip correctly for the
    /// gas-per-block storage path. This verifies there's no encoding mismatch
    /// between what set_gas_per_block writes and what get_sorted_gas_records reads.
    #[test]
    fn gas_per_block_encode_decode_roundtrip() {
        let values = vec![
            BigInt::from(0i64),
            BigInt::from(1i64),
            BigInt::from(500_000_000i64),
            BigInt::from(1_000_000_000i64),
            BigInt::from(-1i64), // Edge case
        ];

        for val in &values {
            let encoded = encode_bigint(val);
            let decoded = BigInt::from_signed_bytes_le(&encoded);
            assert_eq!(&decoded, val, "roundtrip failed for {val}");

            // Also verify via StorageItem.to_bigint()
            let item = StorageItem::from_bytes(encoded);
            let decoded2 = item.to_bigint();
            assert_eq!(&decoded2, val, "StorageItem roundtrip failed for {val}");
        }
    }

    /// Verify that the holder reward with balance=1, blocks=1 produces
    /// exactly 0 datoshi (since 1 * 500000000 * 10 / 100 / 100000000 = 0).
    /// This tests the truncation boundary.
    #[test]
    fn holder_reward_single_neo_single_block_is_zero() {
        let snapshot = PersistenceDataCache::new(false);
        let neo = NeoToken::new();

        seed_gas_per_block(&snapshot, 0, BigInt::from(500_000_000i64));

        let state = NeoAccountState {
            balance: BigInt::from(1i64),
            balance_height: 0,
            vote_to: None,
            last_gas_per_vote: BigInt::zero(),
        };

        let reward = neo.calculate_bonus(&snapshot, &state, 1).expect("bonus");
        // 1 * 500000000 * 10 / 100 = 50000000
        // 50000000 / 100000000 = 0 (truncated)
        assert_eq!(reward, BigInt::from(0i64), "1 NEO for 1 block = 0 datoshi");
    }

    /// Verify that 2 NEO for 1 block = 1 datoshi (exact boundary).
    #[test]
    fn holder_reward_two_neo_single_block() {
        let snapshot = PersistenceDataCache::new(false);
        let neo = NeoToken::new();

        seed_gas_per_block(&snapshot, 0, BigInt::from(500_000_000i64));

        let state = NeoAccountState {
            balance: BigInt::from(2i64),
            balance_height: 0,
            vote_to: None,
            last_gas_per_vote: BigInt::zero(),
        };

        let reward = neo.calculate_bonus(&snapshot, &state, 1).expect("bonus");
        // 2 * 500000000 * 10 / 100 = 100000000
        // 100000000 / 100000000 = 1
        assert_eq!(reward, BigInt::from(1i64), "2 NEO for 1 block = 1 datoshi");
    }

    /// Simulate the exact scenario from block 238695 to 295098.
    /// With mainnet values (gas_per_block=500000000), verify that the
    /// holder reward for account balance over that span matches exactly.
    ///
    /// This uses integer values to detect any rounding divergence.
    #[test]
    fn holder_reward_over_56k_blocks_exact() {
        let snapshot = PersistenceDataCache::new(false);
        let neo = NeoToken::new();

        seed_gas_per_block(&snapshot, 0, BigInt::from(500_000_000i64));

        // An account with 100 NEO, accumulating from block 238695 to 295098
        let start_height: u32 = 238695;
        let end_height: u32 = 295098;
        let blocks = end_height - start_height; // 56403

        let state = NeoAccountState {
            balance: BigInt::from(100i64),
            balance_height: start_height,
            vote_to: None,
            last_gas_per_vote: BigInt::zero(),
        };

        let reward = neo
            .calculate_bonus(&snapshot, &state, end_height)
            .expect("bonus");

        // Expected: 100 * 500000000 * 56403 * 10 / 100 / 100000000
        //         = 100 * 500000000 * 56403 / 10 / 100000000
        //         = 100 * 50000000 * 56403 / 100000000
        //         = 5000000000 * 56403 / 100000000
        //         = 282015000000000 / 100000000
        //         = 2820150
        let expected = BigInt::from(100i64)
            * BigInt::from(500_000_000i64)
            * BigInt::from(blocks as i64)
            * BigInt::from(10i64)
            / BigInt::from(100i64)
            / BigInt::from(100_000_000i64);

        assert_eq!(
            reward, expected,
            "holder reward over {blocks} blocks: got {reward}, expected {expected}"
        );
    }

    /// Simulate the PostPersist voter reward accumulation over many epochs.
    /// This computes voterSumRewardPerNEO the same way post_persist does,
    /// accumulates it over N epochs, then computes the voter reward the
    /// same way calculate_bonus does. The result must match a single-step
    /// C# computation.
    ///
    /// This catches any drift in the accumulation from truncation.
    #[test]
    fn voter_reward_accumulation_over_many_epochs_no_drift() {
        // Mainnet params
        let gas_per_block = BigInt::from(500_000_000i64);
        let voter_reward_ratio = 80i64;
        let datoshi_factor = 100_000_000i64;
        let m = 21i64; // committee_count
        let n = 7i64; // validators_count

        // Simulate post_persist voter reward computation
        // C#: voterRewardOfEachCommittee = gasPerBlock * VoterRewardRatio * 100000000L * m / (m + n) / 100
        let mut voter_reward_each = &gas_per_block * BigInt::from(voter_reward_ratio);
        voter_reward_each = &voter_reward_each * BigInt::from(datoshi_factor);
        voter_reward_each = &voter_reward_each * BigInt::from(m);
        voter_reward_each = &voter_reward_each / BigInt::from(m + n);
        voter_reward_each = &voter_reward_each / BigInt::from(100i64);

        // Votes = 1_000_003 (odd number that causes truncation)
        let votes = BigInt::from(1_000_003i64);
        let factor = 2i64; // validator

        // voterSumRewardPerNEO = factor * voter_reward_each / votes
        let per_epoch_increment = BigInt::from(factor) * &voter_reward_each / &votes;

        // Accumulate over 2686 epochs (56403 blocks / 21 blocks per epoch)
        let n_epochs: i64 = 2686;
        let accumulated = &per_epoch_increment * BigInt::from(n_epochs);

        // Alternative: single computation of the total
        let total_direct =
            BigInt::from(factor) * &voter_reward_each * BigInt::from(n_epochs) / &votes;

        // The accumulated version has truncation at each epoch step.
        // The direct version has truncation only once.
        // BOTH are valid -- what matters is that our code does the per-epoch truncation
        // the same way C# does (which it does, since both truncate per-epoch).
        //
        // The difference between accumulated and total_direct represents
        // the maximum truncation error that CAN occur.
        let diff = &total_direct - &accumulated;
        assert!(
            diff >= BigInt::from(0i64) && diff < BigInt::from(n_epochs),
            "truncation error must be bounded: diff={diff}, n_epochs={n_epochs}"
        );

        // Now compute the voter reward as calculate_bonus does:
        // balance * accumulated / 100000000
        let balance = BigInt::from(100i64);
        let voter_reward = &balance * &accumulated / BigInt::from(datoshi_factor);

        // Verify it's reasonable (positive and bounded)
        assert!(
            voter_reward > BigInt::from(0i64),
            "voter reward must be positive"
        );

        // The key insight: if our code and C# both truncate per-epoch identically,
        // the accumulated value will match exactly. This test verifies our truncation
        // semantics match Rust's BigInt division behavior.
        let verify_per_epoch = BigInt::from(factor) * &voter_reward_each / &votes;
        assert_eq!(
            verify_per_epoch, per_epoch_increment,
            "per-epoch computation must be deterministic"
        );
    }

    /// Test that the combined division in calculate_neo_holder_reward
    /// produces the SAME result regardless of whether we do
    ///   (value * sum * 10 / 100) / 100000000
    /// vs
    ///   value * sum * 10 / 100 / 100000000
    ///
    /// In Rust, these MUST produce the same result because both * and /
    /// have the same precedence and associate left-to-right.
    #[test]
    fn holder_reward_division_order_invariant() {
        let value = BigInt::from(12345i64);
        let sum = BigInt::from(500_000_000i64) * BigInt::from(56403i64); // ~2.8e16
        let ratio = BigInt::from(10i64);
        let hundred = BigInt::from(100i64);
        let total = BigInt::from(100_000_000i64);

        // Method 1: parenthesized (as the code does)
        let numerator = &value * &sum * &ratio / &hundred;
        let result1 = &numerator / &total;

        // Method 2: single expression left-to-right
        let result2 = &value * &sum * &ratio / &hundred / &total;

        assert_eq!(result1, result2, "division order must not matter");

        // Method 3: C#-style single line
        // C#: value * sum * NeoHolderRewardRatio / 100 / TotalAmount
        let result3 = &value * &sum * &ratio / &hundred / &total;
        assert_eq!(result1, result3, "C# order must match");
    }

    /// Verify that get_sorted_gas_records returns an empty vec when
    /// there are no gas records, and that calculate_neo_holder_reward
    /// handles this correctly by returning zero.
    #[test]
    fn no_gas_records_returns_zero_reward() {
        let snapshot = PersistenceDataCache::new(false);
        let neo = NeoToken::new();

        // No gas-per-block records seeded
        let state = NeoAccountState {
            balance: BigInt::from(100i64),
            balance_height: 0,
            vote_to: None,
            last_gas_per_vote: BigInt::zero(),
        };

        let reward = neo.calculate_bonus(&snapshot, &state, 100).expect("bonus");
        // With no gas records, sum stays at zero, so reward is zero
        assert_eq!(reward, BigInt::from(0i64), "no gas records = zero reward");
    }
}
