//!
//! committee.rs - Committee management and validator selection
//!
//! Migrated from `neo-core/src/smart_contract/native/neo_token/committee.rs`.
//! Import adaptation: `crate::smart_contract::env_flags` -> `crate::env_flags`.
//! All other names resolve through `super::*` (neo_token/mod.rs). Body preserved verbatim.

use super::*;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

/// Process-wide decode memoization keyed by the complete current storage value.
///
/// The decode is a pure function of the bytes, so no chain identity, height,
/// balance, or snapshot pointer is retained. It is shared by every `NeoToken`
/// instance on purpose: `GasToken::on_persist` builds a fresh token for each
/// block, and a per-instance memo would decompress the whole committee again on
/// every non-empty block during sync.
static COMMITTEE_DECODE_CACHE: parking_lot::RwLock<Option<CommitteeDecodeCache>> =
    parking_lot::RwLock::new(None);

struct CommitteeDecodeCache {
    encoded: Vec<u8>,
    committee: Vec<(ECPoint, BigInt)>,
    script_hashes: Vec<UInt160>,
    verified_epoch: Option<(usize, u64)>,
}

/// Serializes cache inspection under test only: the test threads share the
/// process-wide entry, so a test that asserts on it holds this lock across the
/// call and the assertion. Reentrant because the decode path takes it too.
#[cfg(test)]
static COMMITTEE_DECODE_CACHE_TEST_LOCK: parking_lot::ReentrantMutex<()> =
    parking_lot::ReentrantMutex::new(());

fn sorted_validators<I: Iterator<Item = ECPoint>>(validators: I) -> Vec<ECPoint> {
    let mut validators: Vec<ECPoint> = validators.collect();
    validators.sort();
    validators
}

fn committee_public_key_from_stack_value(value: &StackValue) -> Result<ECPoint, String> {
    let (StackValue::ByteString(bytes) | StackValue::Buffer(bytes)) = value else {
        return Err("committee entry public key must be byte array".to_string());
    };
    if bytes.len() != 33 {
        return Err("invalid committee public key: expected 33 bytes".to_string());
    }

    ECPoint::decode_compressed_with_curve(neo_cryptography::ECCurve::Secp256r1, bytes)
        .map_err(|e| format!("invalid committee public key: {e}"))
}

/// Precomputed deterministic committee-refresh writes for empty-block batches.
#[derive(Debug)]
pub struct CommitteeRefreshPlan {
    /// Ordered committee member reward `UInt160` script hashes.
    pub script_hashes: Vec<UInt160>,
    /// Canonical `PREFIX_COMMITTEE` storage key in `NeoToken`.
    pub committee_key: StorageKey,
    /// Encoded `(ECPoint, votes)` committee vector for `PREFIX_COMMITTEE`.
    pub encoded_committee: Vec<u8>,
    /// Per-member `(reward_key, delta)` increments added to `PREFIX_VOTER_REWARD_PER_COMMITTEE`.
    pub voter_reward_deltas: Vec<(StorageKey, i128)>,
    /// Whether the ordered public-key list matches the cached committee (so no `CommitteeChanged` event fires).
    pub committee_unchanged: bool,
    /// Whether the stored `PREFIX_COMMITTEE` value already equals the recomputed committee
    /// (so canonical `NeoToken::on_persist` skips the storage write entirely).
    pub skip_committee_write: bool,
}

impl NeoToken {
    /// Determines whether the committee should be refreshed at the specified height.
    /// Committee is refreshed when height is a multiple of committee_members_count.
    /// Matches C# NeoToken.ShouldRefreshCommittee.
    pub fn should_refresh_committee(height: u32, committee_members_count: usize) -> bool {
        if committee_members_count == 0 {
            return false;
        }
        let count_u32 = u32::try_from(committee_members_count).unwrap_or(u32::MAX);
        height.is_multiple_of(count_u32)
    }

    /// Attempts to read the current committee from the snapshot-backed storage used by the
    /// native NEO contract. Returns `None` when the committee cache has not been populated yet.
    pub fn committee_from_snapshot<S>(&self, snapshot: &S) -> Option<Vec<ECPoint>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = StorageKey::create(Self::ID, Self::PREFIX_COMMITTEE);
        let item = snapshot.try_get(&key)?;
        let bytes = item.value_bytes();
        let stack_value = BinarySerializer::deserialize_stack_value(&bytes).ok()?;

        Self::decode_committee_stack_value(stack_value).ok()
    }

    pub(super) fn decode_committee_stack_value(value: StackValue) -> Result<Vec<ECPoint>, String> {
        fn decode_entry(entry: &StackValue) -> Result<Option<ECPoint>, String> {
            let (StackValue::Struct(elements) | StackValue::Array(elements)) = entry else {
                return Ok(None);
            };

            let first = elements
                .first()
                .ok_or_else(|| "committee entry missing public key".to_string())?;
            Ok(Some(committee_public_key_from_stack_value(first)?))
        }

        match value {
            StackValue::Array(items) | StackValue::Struct(items) => {
                let mut committee = Vec::with_capacity(items.len());
                for entry in &items {
                    if let Some(point) = decode_entry(entry)? {
                        committee.push(point);
                    }
                }
                if committee.is_empty() {
                    Err("committee cache empty".to_string())
                } else {
                    Ok(committee)
                }
            }
            _ => Err("unexpected committee cache format".to_string()),
        }
    }

    pub(super) fn committee_from_cache_with_votes<S>(
        &self,
        snapshot: &S,
        settings: &ProtocolSettings,
    ) -> CoreResult<Vec<(ECPoint, BigInt)>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = StorageKey::create(Self::ID, Self::PREFIX_COMMITTEE);
        #[cfg(test)]
        let _test_guard = COMMITTEE_DECODE_CACHE_TEST_LOCK.lock();
        if let Some(item) = snapshot.try_get(&key) {
            let bytes = item.value_bytes();
            if let Some(cache) = COMMITTEE_DECODE_CACHE.read().as_ref()
                && cache.encoded.as_slice() == bytes.as_ref()
            {
                return Ok(cache.committee.clone());
            }
            if !bytes.is_empty()
                && let Ok(stack_value) = BinarySerializer::deserialize_stack_value(&bytes)
                && let Ok(values) = Self::decode_committee_with_votes_value(stack_value)
                && !values.is_empty()
            {
                let script_hashes: Vec<UInt160> = values
                    .iter()
                    .map(|(pk, _)| Contract::create_signature_contract(pk.clone()).script_hash())
                    .collect();
                let mut cache = COMMITTEE_DECODE_CACHE.write();
                *cache = Some(CommitteeDecodeCache {
                    encoded: bytes.into_owned(),
                    committee: values.clone(),
                    script_hashes,
                    verified_epoch: None,
                });
                return Ok(values);
            }
        }
        self.compute_committee_members(snapshot, settings)
    }

    /// Resolves the active committee block-reward `UInt160` script hash without
    /// cloning all committee `ECPoint`/`BigInt` entries or re-hashing the pubkey.
    pub(super) fn committee_reward_account_from_cache_with_epoch<S>(
        &self,
        snapshot: &S,
        settings: &ProtocolSettings,
        reward_index: usize,
        verified_epoch: Option<(usize, u64)>,
    ) -> CoreResult<Option<UInt160>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        #[cfg(test)]
        let _test_guard = COMMITTEE_DECODE_CACHE_TEST_LOCK.lock();
        if let Some(ep) = verified_epoch
            && let Some(cache) = COMMITTEE_DECODE_CACHE.read().as_ref()
            && cache.verified_epoch == Some(ep)
        {
            return Ok(cache.script_hashes.get(reward_index).copied());
        }
        let key = StorageKey::create(Self::ID, Self::PREFIX_COMMITTEE);
        if let Some(item) = snapshot.try_get(&key) {
            let bytes = item.value_bytes();
            let cached_hit = {
                let guard = COMMITTEE_DECODE_CACHE.read();
                guard.as_ref().and_then(|cache| {
                    (cache.encoded.as_slice() == bytes.as_ref()).then_some((
                        cache.script_hashes.get(reward_index).copied(),
                        cache.verified_epoch == verified_epoch,
                    ))
                })
            };
            if let Some((target, epoch_matches)) = cached_hit {
                if !epoch_matches
                    && let Some(ep) = verified_epoch
                    && let Some(cache) = COMMITTEE_DECODE_CACHE.write().as_mut()
                    && cache.encoded.as_slice() == bytes.as_ref()
                {
                    cache.verified_epoch = Some(ep);
                }
                return Ok(target);
            }
            if !bytes.is_empty()
                && let Ok(stack_value) = BinarySerializer::deserialize_stack_value(&bytes)
                && let Ok(values) = Self::decode_committee_with_votes_value(stack_value)
                && !values.is_empty()
            {
                let script_hashes: Vec<UInt160> = values
                    .iter()
                    .map(|(pk, _)| Contract::create_signature_contract(pk.clone()).script_hash())
                    .collect();
                let target = script_hashes.get(reward_index).copied();
                let mut cache = COMMITTEE_DECODE_CACHE.write();
                *cache = Some(CommitteeDecodeCache {
                    encoded: bytes.into_owned(),
                    committee: values,
                    script_hashes,
                    verified_epoch,
                });
                return Ok(target);
            }
        }
        let computed = self.compute_committee_members(snapshot, settings)?;
        Ok(computed
            .get(reward_index)
            .map(|(pk, _)| Contract::create_signature_contract(pk.clone()).script_hash()))
    }

    /// Resolves the decoded committee and the active block-reward `UInt160`
    /// script hash together, reusing the decode cache script hashes instead of
    /// re-hashing a public key on every refresh height.
    pub(super) fn committee_and_reward_account_from_cache_with_epoch<S>(
        &self,
        snapshot: &S,
        settings: &ProtocolSettings,
        reward_index: usize,
        verified_epoch: Option<(usize, u64)>,
    ) -> CoreResult<Option<(Vec<(ECPoint, BigInt)>, UInt160)>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        #[cfg(test)]
        let _test_guard = COMMITTEE_DECODE_CACHE_TEST_LOCK.lock();
        if let Some(ep) = verified_epoch
            && let Some(cache) = COMMITTEE_DECODE_CACHE.read().as_ref()
            && cache.verified_epoch == Some(ep)
        {
            let Some(account) = cache.script_hashes.get(reward_index).copied() else {
                return Ok(None);
            };
            return Ok(Some((cache.committee.clone(), account)));
        }
        let key = StorageKey::create(Self::ID, Self::PREFIX_COMMITTEE);
        if let Some(item) = snapshot.try_get(&key) {
            let bytes = item.value_bytes();
            let cached_hit = {
                let guard = COMMITTEE_DECODE_CACHE.read();
                guard.as_ref().and_then(|cache| {
                    (cache.encoded.as_slice() == bytes.as_ref()).then(|| {
                        (
                            cache
                                .script_hashes
                                .get(reward_index)
                                .copied()
                                .map(|account| (cache.committee.clone(), account)),
                            cache.verified_epoch == verified_epoch,
                        )
                    })
                })
            };
            if let Some((result, epoch_matches)) = cached_hit {
                if !epoch_matches
                    && let Some(ep) = verified_epoch
                    && let Some(cache) = COMMITTEE_DECODE_CACHE.write().as_mut()
                    && cache.encoded.as_slice() == bytes.as_ref()
                {
                    cache.verified_epoch = Some(ep);
                }
                return Ok(result);
            }
            if !bytes.is_empty()
                && let Ok(stack_value) = BinarySerializer::deserialize_stack_value(&bytes)
                && let Ok(values) = Self::decode_committee_with_votes_value(stack_value)
                && !values.is_empty()
            {
                let script_hashes: Vec<UInt160> = values
                    .iter()
                    .map(|(pk, _)| Contract::create_signature_contract(pk.clone()).script_hash())
                    .collect();
                let account = script_hashes.get(reward_index).copied();
                let mut cache = COMMITTEE_DECODE_CACHE.write();
                *cache = Some(CommitteeDecodeCache {
                    encoded: bytes.into_owned(),
                    committee: values.clone(),
                    script_hashes,
                    verified_epoch,
                });
                return Ok(account.map(|account| (values, account)));
            }
        }
        let computed = self.compute_committee_members(snapshot, settings)?;
        let Some(account) = computed
            .get(reward_index)
            .map(|(pk, _)| Contract::create_signature_contract(pk.clone()).script_hash())
        else {
            return Ok(None);
        };
        Ok(Some((computed, account)))
    }

    /// Resolves all active committee block-reward `UInt160` script hashes using
    /// the decode cache when available.
    pub fn committee_script_hashes_snapshot<S>(
        &self,
        snapshot: &S,
        settings: &ProtocolSettings,
    ) -> CoreResult<Vec<UInt160>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = StorageKey::create(Self::ID, Self::PREFIX_COMMITTEE);
        #[cfg(test)]
        let _test_guard = COMMITTEE_DECODE_CACHE_TEST_LOCK.lock();
        if let Some(item) = snapshot.try_get(&key) {
            let bytes = item.value_bytes();
            if let Some(cache) = COMMITTEE_DECODE_CACHE.read().as_ref()
                && cache.encoded.as_slice() == bytes.as_ref()
            {
                return Ok(cache.script_hashes.clone());
            }
            if !bytes.is_empty()
                && let Ok(stack_value) = BinarySerializer::deserialize_stack_value(&bytes)
                && let Ok(values) = Self::decode_committee_with_votes_value(stack_value)
                && !values.is_empty()
            {
                let script_hashes: Vec<UInt160> = values
                    .iter()
                    .map(|(pk, _)| Contract::create_signature_contract(pk.clone()).script_hash())
                    .collect();
                let mut cache = COMMITTEE_DECODE_CACHE.write();
                *cache = Some(CommitteeDecodeCache {
                    encoded: bytes.into_owned(),
                    committee: values,
                    script_hashes: script_hashes.clone(),
                    verified_epoch: None,
                });
                return Ok(script_hashes);
            }
        }
        let computed = self.compute_committee_members(snapshot, settings)?;
        Ok(computed
            .into_iter()
            .map(|(pk, _)| Contract::create_signature_contract(pk).script_hash())
            .collect())
    }

    /// Computes a deterministic batch refresh plan matching `NeoToken::on_persist`
    /// and `NeoToken::post_persist` for empty blocks where voter state does not change.
    pub fn committee_refresh_plan_snapshot<S>(
        &self,
        snapshot: &S,
        settings: &ProtocolSettings,
        gas_per_block: &BigInt,
        gorgon_enabled: bool,
    ) -> CoreResult<Option<CommitteeRefreshPlan>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        use crate::native::security_fixes::SafeArithmetic;

        let committee_count = settings.committee_members_count();
        if committee_count == 0 {
            return Ok(None);
        }
        let validators_count = usize::try_from(settings.validators_count.max(0)).unwrap_or(0);
        let old_committee = self.committee_from_cache_with_votes(snapshot, settings)?;
        let new_committee = self.compute_committee_members(snapshot, settings)?;
        if new_committee.len() != committee_count {
            return Ok(None);
        }
        let committee_unchanged = old_committee.len() == new_committee.len()
            && old_committee
                .iter()
                .zip(&new_committee)
                .all(|((old_pk, _), (new_pk, _))| old_pk == new_pk);

        let committee_key = StorageKey::create(Self::ID, Self::PREFIX_COMMITTEE);
        let skip_committee_write = snapshot.try_get(&committee_key).is_some()
            && old_committee.len() == new_committee.len()
            && old_committee
                .iter()
                .zip(&new_committee)
                .all(|(old, new)| old == new);
        let script_hashes: Vec<UInt160> = new_committee
            .iter()
            .map(|(pk, _)| Contract::create_signature_contract(pk.clone()).script_hash())
            .collect();
        let encoded_committee = Self::encode_committee_with_votes(&new_committee)?;

        let m = i64::try_from(committee_count)
            .map_err(|_| CoreError::native_contract("Committee count exceeds i64 capacity"))?;
        let n = i64::try_from(validators_count)
            .map_err(|_| CoreError::native_contract("Validators count exceeds i64 capacity"))?;
        let mut voter_reward_each =
            SafeArithmetic::safe_mul(gas_per_block, &BigInt::from(Self::VOTER_REWARD_RATIO))?;
        voter_reward_each =
            SafeArithmetic::safe_mul(&voter_reward_each, &BigInt::from(Self::DATOSHI_FACTOR))?;
        voter_reward_each = SafeArithmetic::safe_mul(&voter_reward_each, &BigInt::from(m))?;
        voter_reward_each = SafeArithmetic::safe_div(&voter_reward_each, &BigInt::from(m + n))?;
        voter_reward_each = SafeArithmetic::safe_div(&voter_reward_each, &BigInt::from(100i64))?;

        let mut voter_reward_deltas = Vec::with_capacity(new_committee.len());
        for (idx, (pubkey, cached_votes)) in new_committee.iter().enumerate() {
            let votes = if gorgon_enabled {
                match self.get_candidate_state(snapshot, pubkey) {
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
            let scaled = SafeArithmetic::safe_mul(&BigInt::from(factor), &voter_reward_each)?;
            let per_neo = SafeArithmetic::safe_div(&scaled, &votes)?;
            let Some(delta_i128) = per_neo.to_i128().filter(|&v| v >= 0) else {
                return Ok(None);
            };
            let reward_key = StorageKey::create_with_bytes(
                Self::ID,
                Self::PREFIX_VOTER_REWARD_PER_COMMITTEE,
                pubkey.as_bytes(),
            );
            voter_reward_deltas.push((reward_key, delta_i128));
        }

        Ok(Some(CommitteeRefreshPlan {
            script_hashes,
            committee_key,
            encoded_committee,
            voter_reward_deltas,
            committee_unchanged,
            skip_committee_write,
        }))
    }

    /// Reads a non-negative `i128` integer item from snapshot storage (`0` when absent).
    pub fn read_non_negative_i128<S>(snapshot: &S, key: &StorageKey) -> Option<i128>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        match snapshot.try_get(key) {
            Some(item) => item.to_bigint().to_i128().filter(|&v| v >= 0),
            None => Some(0),
        }
    }

    pub(super) fn decode_committee_with_votes_value(
        value: StackValue,
    ) -> Result<Vec<(ECPoint, BigInt)>, String> {
        fn decode_entry(entry: &StackValue) -> Result<Option<(ECPoint, BigInt)>, String> {
            let (StackValue::Struct(elements) | StackValue::Array(elements)) = entry else {
                return Ok(None);
            };

            if elements.len() < 2 {
                return Ok(None);
            }

            let point = committee_public_key_from_stack_value(&elements[0])?;
            let votes = elements[1]
                .to_bigint()
                .ok_or_else(|| "invalid committee votes".to_string())?;

            Ok(Some((point, votes)))
        }

        match value {
            StackValue::Array(items) | StackValue::Struct(items) => {
                let mut committee = Vec::with_capacity(items.len());
                for entry in &items {
                    if let Some(value) = decode_entry(entry)? {
                        committee.push(value);
                    }
                }
                Ok(committee)
            }
            _ => Err("unexpected committee cache format".to_string()),
        }
    }

    pub(super) fn encode_committee_with_votes(
        committee: &[(ECPoint, BigInt)],
    ) -> CoreResult<Vec<u8>> {
        let value = StackValue::Array(
            committee
                .iter()
                .map(|(pk, votes)| {
                    StackValue::Struct(vec![
                        StackValue::ByteString(pk.as_bytes().to_vec()),
                        StackValue::BigInteger(votes.to_signed_bytes_le()),
                    ])
                })
                .collect(),
        );
        serialize_stack_value_native(&value)
    }

    pub(super) fn compute_committee_members<S>(
        &self,
        snapshot: &S,
        settings: &ProtocolSettings,
    ) -> CoreResult<Vec<(ECPoint, BigInt)>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let voters_key = StorageKey::create(Self::ID, Self::PREFIX_VOTERS_COUNT);
        let voters_count = snapshot
            .try_get(&voters_key)
            .map_or_else(BigInt::zero, |item| item.to_bigint());

        let committee_members_count = settings.committee_members_count();
        let turnout_low = &voters_count * BigInt::from(5i64) < BigInt::from(Self::TOTAL_SUPPLY);
        let profiling = crate::env_flags::persist_profile_enabled();

        if turnout_low {
            let started = profiling.then(std::time::Instant::now);
            let result = self.standby_committee_votes(snapshot, settings);
            if let Some(started) = started {
                tracing::info!(
                    target: "neo",
                    branch = "standby",
                    elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0,
                    "neo-token committee computation profile"
                );
            }
            return result;
        }

        let candidates_started = profiling.then(std::time::Instant::now);
        let candidates = self.get_candidates_internal(snapshot)?;
        if let Some(started) = candidates_started {
            tracing::info!(
                target: "neo",
                branch = "candidates",
                candidate_count = candidates.len(),
                elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0,
                "neo-token committee computation profile"
            );
        }
        if candidates.len() < committee_members_count {
            let mut candidate_votes: BTreeMap<ECPoint, BigInt> = BTreeMap::new();
            for (pk, votes) in candidates {
                candidate_votes.insert(pk, votes);
            }
            return Ok(settings
                .standby_committee
                .iter()
                .map(|pk| {
                    let votes = candidate_votes
                        .get(pk)
                        .cloned()
                        .unwrap_or_else(BigInt::zero);
                    (pk.clone(), votes)
                })
                .collect());
        }

        #[derive(Clone, PartialEq, Eq)]
        struct RankedCandidate {
            pubkey: ECPoint,
            votes: BigInt,
        }

        impl Ord for RankedCandidate {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                self.votes
                    .cmp(&other.votes)
                    .then_with(|| other.pubkey.cmp(&self.pubkey))
            }
        }

        impl PartialOrd for RankedCandidate {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }

        let mut top_candidates: BinaryHeap<Reverse<RankedCandidate>> =
            BinaryHeap::with_capacity(committee_members_count.saturating_add(1));
        for (pubkey, votes) in candidates {
            top_candidates.push(Reverse(RankedCandidate { pubkey, votes }));
            if top_candidates.len() > committee_members_count {
                let _ = top_candidates.pop();
            }
        }

        let mut ordered: Vec<(ECPoint, BigInt)> = top_candidates
            .into_iter()
            .map(|Reverse(candidate)| (candidate.pubkey, candidate.votes))
            .collect();
        ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(ordered)
    }

    fn standby_committee_votes<S>(
        &self,
        snapshot: &S,
        settings: &ProtocolSettings,
    ) -> CoreResult<Vec<(ECPoint, BigInt)>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let standby = &settings.standby_committee;
        if standby.is_empty() {
            return Ok(Vec::new());
        }

        let policy = PolicyContract::new();
        let scan_started =
            crate::env_flags::persist_profile_enabled().then(std::time::Instant::now);
        let mut blocked_count = 0usize;

        let mut scanned_candidates = 0usize;
        let mut votes_by_index = vec![BigInt::zero(); standby.len()];
        let prefix = StorageKey::create(Self::ID, Self::PREFIX_CANDIDATE);
        for (key, item) in snapshot.find(Some(&prefix), SeekDirection::Forward) {
            scanned_candidates += 1;
            if key.id != Self::ID {
                continue;
            }
            let suffix = key.suffix();
            if suffix.first().copied() != Some(Self::PREFIX_CANDIDATE) {
                continue;
            }
            let pk_bytes = &suffix[1..];
            let Some(index) = standby.iter().position(|pk| pk.as_bytes() == pk_bytes) else {
                continue;
            };

            let state = CandidateState::from_storage_item(&item).native_err()?;
            if !state.registered {
                continue;
            }

            let Ok(pk) = ECPoint::decode_compressed_with_curve(
                neo_cryptography::ECCurve::Secp256r1,
                pk_bytes,
            ) else {
                continue;
            };
            let account = Contract::create_signature_contract(pk).script_hash();
            if policy
                .is_blocked_snapshot(snapshot, &account)
                .native_err()?
            {
                blocked_count += 1;
                continue;
            }

            votes_by_index[index] = state.votes;
        }
        if let Some(started) = scan_started {
            tracing::info!(
                target: "neo",
                blocked_count,
                scan_ms = started.elapsed().as_secs_f64() * 1_000.0,
                scanned_candidates,
                "neo-token standby committee scan profile"
            );
        }

        Ok(standby
            .iter()
            .cloned()
            .zip(votes_by_index)
            .collect::<Vec<_>>())
    }

    /// Computes the next block validators from the voted committee, returning the
    /// top `validators_count` public keys sorted by point.
    pub fn compute_next_block_validators_snapshot<S>(
        &self,
        snapshot: &S,
        settings: &ProtocolSettings,
    ) -> CoreResult<Vec<ECPoint>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let validators_count = usize::try_from(settings.validators_count.max(0)).unwrap_or(0);
        let committee = self.compute_committee_members(snapshot, settings)?;
        let mut validators: Vec<ECPoint> = committee
            .into_iter()
            .take(validators_count)
            .map(|(pk, _)| pk)
            .collect();
        validators.sort();
        Ok(validators)
    }

    /// Returns the next block validators as the highest-voted committee members,
    /// limited to `validators_count`.
    pub fn get_next_block_validators_snapshot<S>(
        &self,
        snapshot: &S,
        validators_count: usize,
        settings: &ProtocolSettings,
    ) -> CoreResult<Vec<ECPoint>>
    where
        S: ReadOnlyStoreGeneric<StorageKey, StorageItem>,
    {
        let key = StorageKey::create(Self::ID, Self::PREFIX_COMMITTEE);
        #[cfg(test)]
        let _test_guard = COMMITTEE_DECODE_CACHE_TEST_LOCK.lock();
        if let Some(item) = snapshot.try_get(&key) {
            let bytes = item.value_bytes();
            if let Some(cache) = COMMITTEE_DECODE_CACHE.read().as_ref()
                && cache.encoded.as_slice() == bytes.as_ref()
            {
                return Ok(sorted_validators(
                    cache
                        .committee
                        .iter()
                        .take(validators_count)
                        .map(|(pk, _)| pk.clone()),
                ));
            }
            if !bytes.is_empty()
                && let Ok(stack_value) = BinarySerializer::deserialize_stack_value(&bytes)
                && let Ok(values) = Self::decode_committee_with_votes_value(stack_value)
                && !values.is_empty()
            {
                let validators = sorted_validators(
                    values
                        .iter()
                        .take(validators_count)
                        .map(|(pk, _)| pk.clone()),
                );
                let script_hashes: Vec<UInt160> = values
                    .iter()
                    .map(|(pk, _)| Contract::create_signature_contract(pk.clone()).script_hash())
                    .collect();
                let mut cache = COMMITTEE_DECODE_CACHE.write();
                *cache = Some(CommitteeDecodeCache {
                    encoded: bytes.into_owned(),
                    committee: values,
                    script_hashes,
                    verified_epoch: None,
                });
                return Ok(validators);
            }
        }
        let committee = self.compute_committee_members(snapshot, settings)?;
        Ok(sorted_validators(
            committee
                .into_iter()
                .take(validators_count)
                .map(|(pk, _)| pk),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::Hex;
    use neo_storage::persistence::PersistenceDataCache;

    fn sample_committee_point() -> ECPoint {
        let encoded =
            Hex::try_decode("03b209fd4f53a7170ea4444e0cb0a6bb6a53c2bd016926989cf85f9b0fba17a70c")
                .expect("hex");
        ECPoint::from_bytes(&encoded).expect("valid ECPoint")
    }

    #[test]
    fn committee_public_key_from_stack_value_accepts_byte_arrays() {
        let point = sample_committee_point();
        let bytes = point.as_bytes().to_vec();

        assert_eq!(
            committee_public_key_from_stack_value(&StackValue::ByteString(bytes.clone())).unwrap(),
            point
        );
        assert_eq!(
            committee_public_key_from_stack_value(&StackValue::Buffer(bytes)).unwrap(),
            point
        );
    }

    #[test]
    fn committee_public_key_from_stack_value_rejects_non_byte_arrays() {
        let invalid_values = [
            StackValue::Integer(1),
            StackValue::Boolean(true),
            StackValue::BigInteger(vec![1]),
            StackValue::Null,
        ];

        for value in invalid_values {
            assert_eq!(
                committee_public_key_from_stack_value(&value).unwrap_err(),
                "committee entry public key must be byte array"
            );
        }
    }

    #[test]
    fn committee_public_key_from_stack_value_reports_invalid_points() {
        let err = committee_public_key_from_stack_value(&StackValue::ByteString(vec![1, 2, 3]))
            .unwrap_err();

        assert!(err.starts_with("invalid committee public key:"));
    }

    fn snapshot_with_committee(committee: &[(ECPoint, BigInt)]) -> (PersistenceDataCache, Vec<u8>) {
        let snapshot = PersistenceDataCache::new(false);
        let encoded = NeoToken::encode_committee_with_votes(committee).expect("encode committee");
        snapshot.add(
            StorageKey::create(NeoToken::ID, NeoToken::PREFIX_COMMITTEE),
            StorageItem::from_bytes(encoded.clone()),
        );
        (snapshot, encoded)
    }

    #[test]
    fn committee_decode_cache_reuses_identical_bytes_and_invalidates_on_change() {
        let _test_guard = COMMITTEE_DECODE_CACHE_TEST_LOCK.lock();
        let settings = ProtocolSettings::mainnet();
        let first = vec![(settings.standby_committee[0].clone(), BigInt::from(11))];
        let second = vec![(settings.standby_committee[1].clone(), BigInt::from(22))];
        let (snapshot, first_encoded) = snapshot_with_committee(&first);
        let (_, second_encoded) = snapshot_with_committee(&second);
        let token = NeoToken::new();
        let key = StorageKey::create(NeoToken::ID, NeoToken::PREFIX_COMMITTEE);

        assert_eq!(
            token
                .committee_from_cache_with_votes(&snapshot, &settings)
                .expect("first decode"),
            first
        );
        assert_eq!(
            COMMITTEE_DECODE_CACHE.read().as_ref().unwrap().encoded,
            first_encoded
        );
        assert_eq!(
            token
                .committee_from_cache_with_votes(&snapshot, &settings)
                .expect("cached decode"),
            first
        );

        snapshot.update(key, StorageItem::from_bytes(second_encoded.clone()));
        assert_eq!(
            token
                .committee_from_cache_with_votes(&snapshot, &settings)
                .expect("changed decode"),
            second
        );
        assert_eq!(
            COMMITTEE_DECODE_CACHE.read().as_ref().unwrap().encoded,
            second_encoded
        );
    }

    #[test]
    fn committee_decode_cache_is_shared_across_token_instances() {
        let _test_guard = COMMITTEE_DECODE_CACHE_TEST_LOCK.lock();
        let settings = ProtocolSettings::mainnet();
        let committee = settings
            .standby_committee
            .iter()
            .take(settings.committee_members_count())
            .cloned()
            .map(|pk| (pk, BigInt::from(7)))
            .collect::<Vec<_>>();
        let (snapshot, _) = snapshot_with_committee(&committee);

        // `GasToken::on_persist` builds its own `NeoToken` per block, so the
        // decode made through one instance must serve the next instance.
        assert_eq!(
            NeoToken::new()
                .committee_from_cache_with_votes(&snapshot, &settings)
                .expect("cold decode"),
            committee
        );
        assert_eq!(
            NeoToken::new()
                .committee_from_cache_with_votes(&snapshot, &settings)
                .expect("warm decode through a fresh instance"),
            committee
        );
        assert_eq!(
            COMMITTEE_DECODE_CACHE
                .read()
                .as_ref()
                .map(|cache| cache.committee.clone()),
            Some(committee)
        );
    }

    #[test]
    fn committee_decode_cache_is_safe_across_independent_snapshots() {
        let _test_guard = COMMITTEE_DECODE_CACHE_TEST_LOCK.lock();
        let mainnet = ProtocolSettings::mainnet();
        let testnet = ProtocolSettings::testnet();
        let committee = vec![(mainnet.standby_committee[0].clone(), BigInt::from(37))];
        let (first_snapshot, encoded) = snapshot_with_committee(&committee);
        let (second_snapshot, second_encoded) = snapshot_with_committee(&committee);
        assert_eq!(encoded, second_encoded);

        // Deliberately vary unrelated chain state. The cache may reuse only the
        // pure decode result because the complete committee value is identical.
        second_snapshot.add(
            StorageKey::create(NeoToken::ID, NeoToken::PREFIX_VOTERS_COUNT),
            StorageItem::from_bytes(vec![1]),
        );
        let token = NeoToken::new();
        assert_eq!(
            token
                .committee_from_cache_with_votes(&first_snapshot, &mainnet)
                .expect("mainnet decode"),
            committee
        );
        assert_eq!(
            token
                .committee_from_cache_with_votes(&second_snapshot, &testnet)
                .expect("independent snapshot decode"),
            committee
        );
        assert_eq!(
            COMMITTEE_DECODE_CACHE.read().as_ref().unwrap().encoded,
            encoded
        );
    }
}
