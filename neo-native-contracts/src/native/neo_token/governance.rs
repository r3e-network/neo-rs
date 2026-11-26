//!
//! governance.rs - Voting, candidate registration, and committee management
//!
//! Migrated from `neo-core/src/smart_contract/native/neo_token/governance.rs`.
//! Import adaptation applied per task-120 mapping:
//!   crate::smart_contract::find_options::FindOptions -> neo_primitives::FindOptions
//!   crate::smart_contract::iterators::StorageIterator -> neo_smart_contract::iterators::StorageIterator
//!   crate::smart_contract::native::security_fixes     -> crate::native::security_fixes
//!   crate::smart_contract::env_flags                  -> neo_smart_contract::env_flags

use super::*;
use crate::native::helpers::encode_bigint;
use crate::native::security_fixes::{
    ReentrancyGuardType, SafeArithmetic, SecurityContext, StateValidator,
};
use neo_primitives::FindOptions;
use neo_smart_contract::iterators::StorageIterator;

/// Outcome of the last GAS-per-block resolution, kept for the next block.
struct GasPerBlockMemo {
    /// Identity of the store the records were read from; `0` is never memoized.
    store_token: usize,
    /// Hash of the block whose post-persist resolved the records.
    block_hash: neo_primitives::UInt256,
    /// Index the scan covered (records at or below it).
    resolved_index: u32,
    /// Index of the record that decided the value; `0` when the default applied.
    record_index: u32,
    /// Value of that record; `None` when the default applied.
    record_gas: Option<BigInt>,
}

static GAS_PER_BLOCK_MEMO: parking_lot::RwLock<Option<GasPerBlockMemo>> =
    parking_lot::RwLock::new(None);

/// Hits served from the memo, so tests can prove which path ran.
#[cfg(test)]
pub(super) static GAS_PER_BLOCK_MEMO_HITS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Serializes tests that assert on the process-wide memo.
#[cfg(test)]
pub(super) static GAS_PER_BLOCK_MEMO_TEST_LOCK: parking_lot::Mutex<()> =
    parking_lot::Mutex::new(());

impl NeoToken {
    /// unclaimedGas invoke wrapper
    pub(super) fn unclaimed_gas_invoke(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        if args.len() < 2 {
            return Err(CoreError::native_contract(
                "unclaimedGas expects account and end arguments".to_string(),
            ));
        }
        let account = Self::ft_read_account(&args[0])?;
        let end = if args[1].is_empty() {
            0
        } else {
            BigInt::from_signed_bytes_le(&args[1])
                .to_u32()
                .ok_or_else(|| {
                    CoreError::native_contract("Invalid end block argument".to_string())
                })?
        };
        let snapshot = engine.snapshot_cache();
        let expect_end = engine.persisting_block().map_or_else(
            || {
                LedgerContract::new()
                    .current_index(snapshot.as_ref())
                    .unwrap_or(0)
                    + 1
            },
            neo_protocol::payloads::Block::index,
        );
        if end != expect_end {
            return Err(CoreError::native_contract(
                "end height must equal current height + 1".to_string(),
            ));
        }
        let gas = self.unclaimed_gas(snapshot.as_ref(), &account, end)?;
        Ok(encode_bigint(&gas))
    }

    /// getAccountState invoke wrapper
    pub(super) fn get_account_state_invoke(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        if args.is_empty() {
            return Err(CoreError::native_contract(
                "getAccountState expects account argument".to_string(),
            ));
        }
        let account = Self::ft_read_account(&args[0])?;
        let snapshot = engine.snapshot_cache();
        match self.get_account_state(snapshot.as_ref(), &account)? {
            Some(state) => {
                let bytes = serialize_stack_value_native(&state.to_stack_value())?;
                Ok(bytes)
            }
            None => Ok(vec![]), // Null for non-existent account
        }
    }

    /// getCandidates - returns top candidates with votes
    pub(super) fn get_candidates(&self, engine: &mut ApplicationEngine) -> CoreResult<Vec<u8>> {
        let snapshot = engine.snapshot_cache();
        let candidates = self.get_candidates_internal(snapshot.as_ref())?;
        // Return as serialized array (limited to 256 candidates per C# spec)
        let limited: Vec<_> = candidates.into_iter().take(256).collect();
        let items: Vec<StackValue> = limited
            .iter()
            .map(|(pk, votes)| {
                StackValue::Struct(vec![
                    StackValue::ByteString(pk.as_bytes().to_vec()),
                    StackValue::BigInteger(votes.to_signed_bytes_le()),
                ])
            })
            .collect();
        let array = StackValue::Array(items);
        let bytes = serialize_stack_value_native(&array)?;
        Ok(bytes)
    }

    /// getAllCandidates - returns iterator over all candidates
    pub(super) fn get_all_candidates(&self, engine: &mut ApplicationEngine) -> CoreResult<Vec<u8>> {
        let snapshot = engine.snapshot_cache();
        let prefix = StorageKey::create(Self::ID, Self::PREFIX_CANDIDATE);
        let policy = PolicyContract::new();
        let mut entries = Vec::new();

        for (key, item) in snapshot.find(Some(&prefix), SeekDirection::Forward) {
            if key.id != Self::ID {
                continue;
            }
            let suffix = key.suffix();
            if suffix.first().copied() != Some(Self::PREFIX_CANDIDATE) {
                continue;
            }

            let pk_bytes = &suffix[1..];
            let Ok(pk) = ECPoint::from_bytes(pk_bytes) else {
                continue;
            };

            let state = CandidateState::from_storage_item(&item).native_err()?;
            if !state.registered {
                continue;
            }

            let candidate_account = Contract::create_signature_contract(pk.clone()).script_hash();
            if policy
                .is_blocked_snapshot(snapshot.as_ref(), &candidate_account)
                .unwrap_or(false)
            {
                continue;
            }

            entries.push((key, item));
        }

        let options =
            FindOptions::RemovePrefix | FindOptions::DeserializeValues | FindOptions::PickField1;
        let iterator = StorageIterator::new(entries, 1, options);
        let iterator_id = engine.store_storage_iterator(iterator).native_err()?;

        Ok(iterator_id.to_le_bytes().to_vec())
    }

    /// getCandidateVote - returns vote count for specific candidate
    pub(super) fn get_candidate_vote(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        if args.is_empty() {
            return Err(CoreError::native_contract(
                "getCandidateVote expects public key argument".to_string(),
            ));
        }
        let pubkey = self.read_public_key(&args[0])?;
        let snapshot = engine.snapshot_cache();
        if let Some(state) = self.get_candidate_state(snapshot.as_ref(), &pubkey)?
            && state.registered
        {
            Ok(encode_bigint(&state.votes))
        } else {
            Ok(encode_bigint(&BigInt::from(-1)))
        }
    }

    /// Snapshot helper for retrieving a candidate's vote count.
    pub fn get_candidate_vote_snapshot<S>(
        &self,
        snapshot: &S,
        pubkey: &ECPoint,
    ) -> CoreResult<BigInt>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        if let Some(state) = self.get_candidate_state(snapshot, pubkey)?
            && state.registered
        {
            Ok(state.votes)
        } else {
            Ok(BigInt::from(-1))
        }
    }

    pub(super) fn get_candidate_state<S>(
        &self,
        snapshot: &S,
        pubkey: &ECPoint,
    ) -> CoreResult<Option<CandidateState>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key =
            StorageKey::create_with_bytes(Self::ID, Self::PREFIX_CANDIDATE, pubkey.as_bytes());
        let Some(item) = snapshot.try_get(&key) else {
            return Ok(None);
        };
        CandidateState::from_storage_item(&item)
            .map(Some)
            .native_err()
    }

    pub(super) fn write_candidate_state(
        &self,
        context: &StorageContext,
        engine: &mut ApplicationEngine,
        pubkey: &ECPoint,
        state: &CandidateState,
    ) -> CoreResult<()> {
        let candidate_suffix =
            StorageKey::create_with_bytes(Self::ID, Self::PREFIX_CANDIDATE, pubkey.as_bytes())
                .suffix()
                .to_vec();
        if !state.registered && state.votes.is_zero() {
            engine.delete_storage_item(context, &candidate_suffix)?;
            let voter_reward_suffix = StorageKey::create_with_bytes(
                Self::ID,
                Self::PREFIX_VOTER_REWARD_PER_COMMITTEE,
                pubkey.as_bytes(),
            )
            .suffix()
            .to_vec();
            engine.delete_storage_item(context, &voter_reward_suffix)?;
            return Ok(());
        }

        let bytes = serialize_stack_value_native(&state.to_stack_value())?;
        engine.put_storage_item(context, &candidate_suffix, &bytes)?;
        Ok(())
    }

    /// Internal helper to get candidates from storage
    pub(super) fn get_candidates_internal<S>(
        &self,
        snapshot: &S,
    ) -> CoreResult<Vec<(ECPoint, BigInt)>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let prefix = StorageKey::create(Self::ID, Self::PREFIX_CANDIDATE);
        let mut candidates = Vec::new();
        let profiling = neo_smart_contract::env_flags::persist_profile_enabled();
        let blocked_started = profiling.then(std::time::Instant::now);
        let policy = PolicyContract::new();
        let blocked_accounts = policy.blocked_accounts_snapshot(snapshot);
        let blocked_ms =
            blocked_started.map_or(0.0, |started| started.elapsed().as_secs_f64() * 1_000.0);
        let has_blocked_accounts = !blocked_accounts.is_empty();
        let scan_started = profiling.then(std::time::Instant::now);
        let mut scanned_entries = 0usize;
        for (key, item) in snapshot.find(Some(&prefix), SeekDirection::Forward) {
            scanned_entries += 1;
            if key.id != Self::ID {
                continue;
            }
            let suffix = key.suffix();
            if suffix.first().copied() != Some(Self::PREFIX_CANDIDATE) {
                continue;
            }
            // Extract public key from suffix (after prefix byte)
            let pk_bytes = &suffix[1..];
            let Ok(pk) = ECPoint::from_bytes(pk_bytes) else {
                continue;
            };

            let state = CandidateState::from_storage_item(&item).native_err()?;
            if !state.registered {
                continue;
            }

            // Only the blocked-account filter needs the account hash, and that
            // list is empty outside governance attacks; skip the hash otherwise.
            if has_blocked_accounts
                && blocked_accounts
                    .contains(&Contract::create_signature_contract(pk.clone()).script_hash())
            {
                continue;
            }

            candidates.push((pk, state.votes));
        }
        if let Some(started) = scan_started {
            tracing::info!(
                target: "neo",
                blocked_ms,
                blocked_count = blocked_accounts.len(),
                scan_ms = started.elapsed().as_secs_f64() * 1_000.0,
                scanned_entries,
                registered_candidates = candidates.len(),
                "neo-token candidate storage scan profile"
            );
        }
        Ok(candidates)
    }

    /// Snapshot helper for retrieving the registered candidates (limited to 256).
    pub fn get_candidates_snapshot<S>(&self, snapshot: &S) -> CoreResult<Vec<(ECPoint, BigInt)>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let candidates = self.get_candidates_internal(snapshot)?;
        Ok(candidates.into_iter().take(256).collect())
    }

    /// getCommittee - returns current committee members
    pub(super) fn get_committee(&self, engine: &mut ApplicationEngine) -> CoreResult<Vec<u8>> {
        let snapshot = engine.snapshot_cache();
        let committee =
            self.committee_from_cache_with_votes(snapshot.as_ref(), engine.protocol_settings())?;
        let mut keys: Vec<ECPoint> = committee.into_iter().map(|(pk, _)| pk).collect();
        keys.sort();
        let items: Vec<StackValue> = keys
            .iter()
            .map(|pk| StackValue::ByteString(pk.as_bytes().to_vec()))
            .collect();
        let array = StackValue::Array(items);
        let bytes = serialize_stack_value_native(&array)?;
        Ok(bytes)
    }

    pub(super) fn get_committee_address(
        &self,
        engine: &mut ApplicationEngine,
    ) -> CoreResult<Vec<u8>> {
        let snapshot = engine.snapshot_cache();
        let committee =
            self.committee_from_cache_with_votes(snapshot.as_ref(), engine.protocol_settings())?;
        let mut keys: Vec<ECPoint> = committee.into_iter().map(|(pk, _)| pk).collect();
        keys.sort();
        if keys.is_empty() {
            return Ok(vec![]);
        }
        let m = keys.len() - (keys.len().saturating_sub(1)) / 2;
        let redeem = Contract::create_multi_sig_redeem_script(m, &keys);
        Ok(UInt160::from_script(&redeem).to_bytes())
    }

    /// getNextBlockValidators - returns validators for next block
    pub(super) fn get_next_block_validators(
        &self,
        engine: &mut ApplicationEngine,
    ) -> CoreResult<Vec<u8>> {
        let snapshot = engine.snapshot_cache();
        let validators = self.get_next_block_validators_snapshot(
            snapshot.as_ref(),
            usize::try_from(engine.protocol_settings().validators_count.max(0)).unwrap_or(0),
            engine.protocol_settings(),
        )?;
        let items: Vec<StackValue> = validators
            .iter()
            .map(|pk| StackValue::ByteString(pk.as_bytes().to_vec()))
            .collect();
        let array = StackValue::Array(items);
        let bytes = serialize_stack_value_native(&array)?;
        Ok(bytes)
    }

    /// getGasPerBlock - returns current GAS generation rate per block
    pub(super) fn get_gas_per_block(&self, engine: &mut ApplicationEngine) -> CoreResult<Vec<u8>> {
        let snapshot = engine.snapshot_cache();
        let ledger = LedgerContract::new();
        let current_index = ledger.current_index(snapshot.as_ref()).unwrap_or(0);
        let gas_per_block =
            self.get_gas_per_block_internal(snapshot.as_ref(), current_index.saturating_add(1));
        Ok(encode_bigint(&gas_per_block))
    }

    /// Internal helper to get GAS per block at specific height
    pub(super) fn get_gas_per_block_internal<S>(&self, snapshot: &S, index: u32) -> BigInt
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let records = self.get_sorted_gas_records(snapshot, index);
        records
            .first()
            .map_or_else(|| BigInt::from(5_00000000i64), |(_, gas)| gas.clone()) // Default 5 GAS per block
    }

    /// Storage key of the GAS-per-block record written for `index`.
    fn gas_per_block_key(index: u32) -> StorageKey {
        StorageKey::create_with_bytes(Self::ID, Self::PREFIX_GAS_PER_BLOCK, &index.to_be_bytes())
    }

    /// GAS per block for the post-persist step of `block`; `index` is the record
    /// index that applies to it, as passed to [`Self::get_gas_per_block_internal`].
    ///
    /// `setGasPerBlock` only writes the record of the persisting block, so a
    /// chain normally resolves to the same record for many blocks. The last
    /// resolution is kept process-wide and the reverse scan (a RocksDB iterator
    /// per block) is skipped when the caller proves it continues that
    /// resolution:
    ///
    /// * the same store, and `block` directly extends the memoized block;
    /// * `index` is exactly one past the memoized range and no higher than the
    ///   record `block` itself can write, so every lower record was covered by
    ///   the memoized scan;
    /// * no record exists at `index`, and the record that decided the memoized
    ///   value still holds that value.
    ///
    /// Anything else, or a store without identity, takes the full scan.
    pub(super) fn get_gas_per_block_for_block<S>(
        &self,
        snapshot: &S,
        block: &neo_protocol::payloads::Block,
        index: u32,
    ) -> BigInt
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let store_token = snapshot.store_token();
        let mut decided = None;
        if store_token != 0 {
            let memo = GAS_PER_BLOCK_MEMO.read();
            if let Some(memo) = memo.as_ref()
                && memo.store_token == store_token
                && memo.block_hash == *block.prev_hash()
                && index == memo.resolved_index.wrapping_add(1)
                && index <= block.index().saturating_add(1)
                && snapshot.try_get(&Self::gas_per_block_key(index)).is_none()
                && snapshot
                    .try_get(&Self::gas_per_block_key(memo.record_index))
                    .map(|item| item.to_bigint())
                    == memo.record_gas
            {
                decided = Some((memo.record_index, memo.record_gas.clone()));
                #[cfg(test)]
                GAS_PER_BLOCK_MEMO_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let (record_index, record_gas) = decided.unwrap_or_else(|| {
            self.get_sorted_gas_records(snapshot, index)
                .into_iter()
                .next()
                .map_or((0, None), |(index, gas)| (index, Some(gas)))
        });
        if store_token != 0 {
            *GAS_PER_BLOCK_MEMO.write() = Some(GasPerBlockMemo {
                store_token,
                // The block hash is its header hash; hashing the header alone
                // avoids cloning the transaction list.
                block_hash: neo_primitives::Verifiable::hash(&block.header)
                    .unwrap_or_else(|_| neo_primitives::UInt256::zero()),
                resolved_index: index,
                record_index,
                record_gas: record_gas.clone(),
            });
        }
        record_gas.unwrap_or_else(|| BigInt::from(5_00000000i64))
    }

    /// getRegisterPrice - returns current candidate registration price
    pub(super) fn get_register_price(&self, engine: &mut ApplicationEngine) -> CoreResult<Vec<u8>> {
        let snapshot = engine.snapshot_cache();
        let key = StorageKey::create(Self::ID, Self::PREFIX_REGISTER_PRICE);
        let price = snapshot.as_ref().try_get(&key).map_or_else(
            || BigInt::from(Self::DEFAULT_REGISTER_PRICE),
            |item| item.to_bigint(),
        );
        Ok(encode_bigint(&price))
    }

    /// onNEP17Payment - candidate registration via GAS transfer (Echidna+).
    pub(super) fn on_nep17_payment(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        if args.len() < 3 {
            return Err(CoreError::native_contract(
                "onNEP17Payment expects from, amount, and data arguments".to_string(),
            ));
        }

        let gas_hash = GasToken::new().hash();
        if engine.calling_script_hash() != gas_hash {
            return Err(CoreError::native_contract(
                "Only GAS contract can call this method".to_string(),
            ));
        }

        let from = Self::ft_read_account(&args[0])?;
        let amount = Self::decode_amount(&args[1]);
        let pubkey = self.read_public_key(&args[2])?;

        let snapshot = engine.snapshot_cache();
        let register_price_key = StorageKey::create(Self::ID, Self::PREFIX_REGISTER_PRICE);
        let expected_price = snapshot.as_ref().try_get(&register_price_key).map_or_else(
            || BigInt::from(Self::DEFAULT_REGISTER_PRICE),
            |item| item.to_bigint(),
        );

        if amount != expected_price {
            return Err(CoreError::native_contract(format!(
                "Incorrect GAS amount. Expected {expected_price} but received {amount}"
            )));
        }

        if !self.register_internal(engine, &pubkey)? {
            return Err(CoreError::native_contract(
                "Failed to register candidate".to_string(),
            ));
        }

        // Burn the GAS payment from this contract (matches C# GAS.Burn(engine, Hash, amount)).
        GasToken::new().burn(engine, &self.hash(), &amount)?;

        // `from` is unused for state changes, but must be read to match the ABI.
        let _ = from;
        Ok(vec![])
    }

    /// registerCandidate - registers a public key as validator candidate
    pub(super) fn register_candidate(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        if args.is_empty() {
            return Err(CoreError::native_contract(
                "registerCandidate expects public key argument".to_string(),
            ));
        }
        let pubkey = self.read_public_key(&args[0])?;
        let account = Contract::create_signature_contract(pubkey.clone()).script_hash();
        let echidna_enabled = engine.is_hardfork_enabled(Hardfork::HfEchidna);
        if !echidna_enabled && !engine.check_witness_hash(&account)? {
            return Ok(vec![0]);
        }

        // Charge registration fee as execution fee (matches C# AddFee).
        let snapshot = engine.snapshot_cache();
        let key = StorageKey::create(Self::ID, Self::PREFIX_REGISTER_PRICE);
        let price = snapshot.as_ref().try_get(&key).map_or_else(
            || BigInt::from(Self::DEFAULT_REGISTER_PRICE),
            |item| item.to_bigint(),
        );
        if price.is_negative() {
            return Err(CoreError::native_contract(
                "Registration price cannot be negative".to_string(),
            ));
        }
        if !price.is_zero() {
            let fee = price
                .to_u64()
                .ok_or_else(|| CoreError::native_contract("Register price overflow"))?;
            engine.add_runtime_fee(fee)?;
        }

        Ok(vec![u8::from(self.register_internal(engine, &pubkey)?)])
    }

    pub(super) fn register_internal(
        &self,
        engine: &mut ApplicationEngine,
        pubkey: &ECPoint,
    ) -> CoreResult<bool> {
        // C# `NeoToken.RegisterInternal` opens with this check *unconditionally*;
        // `RegisterCandidate` only duplicates it pre-Echidna. Without it here,
        // post-Echidna (mainnet today) anyone could register any public key as a
        // consensus candidate without that key holder's signature.
        let account = Contract::create_signature_contract(pubkey.clone()).script_hash();
        if !engine.check_witness_hash(&account)? {
            return Ok(false);
        }

        let snapshot = engine.snapshot_cache();
        let mut state = self
            .get_candidate_state(snapshot.as_ref(), pubkey)?
            .unwrap_or_default();
        if state.registered {
            return Ok(true);
        }

        state.registered = true;
        let context = engine.get_native_storage_context(&self.hash())?;
        self.write_candidate_state(&context, engine, pubkey, &state)?;

        engine
            .send_notification(
                self.hash(),
                "CandidateStateChanged".to_string(),
                vec![
                    StackItem::from_byte_string(pubkey.as_bytes().to_vec()),
                    StackItem::from_bool(true),
                    StackItem::from_int(state.votes.clone()),
                ],
            )
            .native_err()?;

        Ok(true)
    }

    /// unregisterCandidate - removes a public key from candidates
    pub(super) fn unregister_candidate(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        if args.is_empty() {
            return Err(CoreError::native_contract(
                "unregisterCandidate expects public key argument".to_string(),
            ));
        }
        let pubkey = self.read_public_key(&args[0])?;

        let account = Contract::create_signature_contract(pubkey.clone()).script_hash();
        if !engine.check_witness_hash(&account)? {
            return Ok(vec![0]);
        }

        let snapshot = engine.snapshot_cache();
        let Some(mut state) = self.get_candidate_state(snapshot.as_ref(), &pubkey)? else {
            return Ok(vec![1]);
        };
        if !state.registered {
            return Ok(vec![1]);
        }

        state.registered = false;
        let context = engine.get_native_storage_context(&self.hash())?;
        self.write_candidate_state(&context, engine, &pubkey, &state)?;

        engine
            .send_notification(
                self.hash(),
                "CandidateStateChanged".to_string(),
                vec![
                    StackItem::from_byte_string(pubkey.as_bytes().to_vec()),
                    StackItem::from_bool(false),
                    StackItem::from_int(state.votes.clone()),
                ],
            )
            .native_err()?;

        Ok(vec![1])
    }

    /// vote - allows NEO holders to vote for a candidate
    pub(super) fn vote(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        if args.len() < 2 {
            return Err(CoreError::native_contract(
                "vote expects account and voteTo arguments".to_string(),
            ));
        }

        let account = Self::ft_read_account(&args[0])?;
        // A Null StackItem is serialized as [0x00] (BinarySerializer type tag for Any/Null).
        // Check for both empty and the serialized-null sentinel.
        let vote_to = if args[1].is_empty() || args[1] == [0x00] {
            None
        } else {
            Some(self.read_public_key(&args[1])?)
        };

        if !engine.check_witness_hash(&account)? {
            return Ok(vec![0]);
        }

        Ok(vec![u8::from(
            self.vote_internal(engine, &account, vote_to, None)?,
        )])
    }

    /// voteInternal - actual voting logic (bypasses witness check)
    ///
    /// `gas_recipient` mirrors C# `VoteInternal(engine, account, voteTo, gasRecipient)`:
    /// when `Some`, the accrued GAS is minted there instead of `account`. Policy's
    /// `BlockAccount` uses it from Huyao on to redirect a blocked account's reward
    /// to the Treasury.
    pub(crate) fn vote_internal(
        &self,
        engine: &mut ApplicationEngine,
        account: &UInt160,
        vote_to: Option<ECPoint>,
        gas_recipient: Option<UInt160>,
    ) -> CoreResult<bool> {
        // Enter reentrancy guard
        let _guard = SecurityContext::enter_guard(ReentrancyGuardType::NeoVote)?;

        let snapshot = engine.snapshot_cache();
        let snapshot_ref = snapshot.as_ref();
        let context = engine.get_native_storage_context(&self.hash())?;

        let Some(mut state_account) = self.get_account_state(snapshot_ref, account)? else {
            return Ok(false);
        };

        // Validate account state
        if state_account.balance.is_zero() {
            return Ok(false);
        }
        StateValidator::validate_account_state(
            &state_account.balance,
            state_account.balance_height,
            engine.current_block_index(),
        )?;

        let mut validator_new: Option<CandidateState> = None;
        if let Some(ref pk) = vote_to {
            let Some(state) = self.get_candidate_state(snapshot_ref, pk)? else {
                return Ok(false);
            };
            if !state.registered {
                return Ok(false);
            }
            StateValidator::validate_candidate_state(state.registered, &state.votes)?;
            validator_new = Some(state);
        }

        // Update voters count when switching between voting/non-voting.
        if state_account.vote_to.is_none() ^ vote_to.is_none() {
            let voters_key = StorageKey::create(Self::ID, Self::PREFIX_VOTERS_COUNT);
            let current_voters = snapshot_ref
                .try_get(&voters_key)
                .map_or_else(BigInt::zero, |item| item.to_bigint());

            // Validate voters count
            StateValidator::validate_voters_count(&current_voters, &current_voters)?;

            let delta = if state_account.vote_to.is_none() {
                state_account.balance.clone()
            } else {
                -state_account.balance.clone()
            };

            // Use safe arithmetic
            let updated_voters = SafeArithmetic::safe_add(&current_voters, &delta)?;

            // Validate updated voters count
            StateValidator::validate_voters_count(&updated_voters, &updated_voters)?;

            engine.put_storage_item(
                &context,
                voters_key.suffix(),
                &encode_bigint(&updated_voters),
            )?;
        }

        let gas_distribution = self.distribute_gas(engine, account, &mut state_account)?;

        let from = state_account.vote_to.clone();

        // In C#, candidate vote modifications use shared mutable references via
        // GetAndChange. For re-votes (same candidate), subtract + add cancel out
        // through the shared object, producing zero net change. Since Rust uses
        // value copies, we must only modify candidate votes when actually changing.
        if from.as_ref() != vote_to.as_ref() {
            // Remove votes from previous candidate.
            if let Some(old_vote) = from.as_ref() {
                let mut old_state = self
                    .get_candidate_state(snapshot_ref, old_vote)?
                    .unwrap_or_default();
                StateValidator::validate_candidate_state(old_state.registered, &old_state.votes)?;
                old_state.votes =
                    SafeArithmetic::safe_sub(&old_state.votes, &state_account.balance)?;
                self.write_candidate_state(&context, engine, old_vote, &old_state)?;
            }

            // Add votes to new candidate.
            if let Some(mut new_state) = validator_new {
                new_state.votes =
                    SafeArithmetic::safe_add(&new_state.votes, &state_account.balance)?;
                StateValidator::validate_candidate_state(new_state.registered, &new_state.votes)?;
                self.write_candidate_state(
                    &context,
                    engine,
                    vote_to.as_ref().unwrap(),
                    &new_state,
                )?;
            }
        }

        state_account.vote_to.clone_from(&vote_to);

        // C# Vote updates LastGasPerVote based on the new vote target:
        // - Voting for a candidate: set to latest accumulated reward for that candidate
        // - Unvoting (null): reset to 0
        // (DistributeGas separately updates lgpv for the OLD vote target before this.)
        if let Some(ref pk) = vote_to {
            let snapshot = engine.snapshot_cache();
            state_account.last_gas_per_vote = self.latest_gas_per_vote(snapshot.as_ref(), pk);
        } else {
            state_account.last_gas_per_vote = BigInt::zero();
        }

        self.write_account_state(&context, engine, account, &state_account)?;

        engine
            .send_notification(
                self.hash(),
                "Vote".to_string(),
                vec![
                    StackItem::from_byte_string(account.to_bytes()),
                    from.as_ref().map_or_else(StackItem::null, |pk| {
                        StackItem::from_byte_string(pk.as_bytes().to_vec())
                    }),
                    vote_to.as_ref().map_or_else(StackItem::null, |pk| {
                        StackItem::from_byte_string(pk.as_bytes().to_vec())
                    }),
                    StackItem::from_int(state_account.balance.clone()),
                ],
            )
            .native_err()?;

        if let Some(reward) = gas_distribution {
            let recipient = gas_recipient.as_ref().unwrap_or(account);
            GasToken::new().mint(engine, recipient, &reward, true)?;
        }

        Ok(true)
    }

    /// setGasPerBlock - sets GAS generation rate (committee only)
    pub(super) fn set_gas_per_block(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        let snapshot = engine.snapshot_cache();
        // Verify committee witness against current committee address.
        let committee_address =
            NativeHelpers::committee_address(engine.protocol_settings(), Some(snapshot.as_ref()));
        if !engine.check_witness_hash(&committee_address)? {
            return Err(CoreError::native_contract(
                "setGasPerBlock requires committee witness".to_string(),
            ));
        }

        if args.is_empty() {
            return Err(CoreError::native_contract(
                "setGasPerBlock expects gasPerBlock argument".to_string(),
            ));
        }
        let gas_per_block = Self::decode_amount(&args[0]);
        if gas_per_block.is_negative() || gas_per_block > BigInt::from(10_00000000i64) {
            return Err(CoreError::native_contract(
                "Invalid gasPerBlock value (must be 0-10 GAS)".to_string(),
            ));
        }

        let ledger = LedgerContract::new();
        let fallback_index = ledger
            .current_index(snapshot.as_ref())
            .unwrap_or(0)
            .saturating_add(1);
        let index = engine
            .persisting_block()
            .map_or(fallback_index, |b| b.index().saturating_add(1));

        let context = engine.get_native_storage_context(&self.hash())?;
        // Create key with block index suffix
        let mut key_data = vec![Self::PREFIX_GAS_PER_BLOCK];
        key_data.extend_from_slice(&index.to_be_bytes());

        engine.put_storage_item(&context, &key_data, &encode_bigint(&gas_per_block))?;
        Ok(vec![])
    }

    /// setRegisterPrice - sets candidate registration price (committee only)
    pub(super) fn set_register_price(
        &self,
        engine: &mut ApplicationEngine,
        args: &[Vec<u8>],
    ) -> CoreResult<Vec<u8>> {
        let snapshot = engine.snapshot_cache();
        let committee_address =
            NativeHelpers::committee_address(engine.protocol_settings(), Some(snapshot.as_ref()));
        if !engine.check_witness_hash(&committee_address)? {
            return Err(CoreError::native_contract(
                "setRegisterPrice requires committee witness".to_string(),
            ));
        }

        if args.is_empty() {
            return Err(CoreError::native_contract(
                "setRegisterPrice expects price argument".to_string(),
            ));
        }
        let price = Self::decode_amount(&args[0]);
        if price.is_negative() || price.is_zero() {
            return Err(CoreError::native_contract(
                "Register price must be positive".to_string(),
            ));
        }

        let context = engine.get_native_storage_context(&self.hash())?;
        let key = StorageKey::create(Self::ID, Self::PREFIX_REGISTER_PRICE)
            .suffix()
            .to_vec();
        engine.put_storage_item(&context, &key, &encode_bigint(&price))?;
        Ok(vec![])
    }
}
