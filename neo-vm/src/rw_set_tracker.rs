//! Read-write set tracking for optimistically parallel transaction execution.
//!
//! A [`RwSetTracker`] records the state keys a single transaction observed and
//! modified, so a scheduler can decide - without re-executing it - whether a
//! later transaction invalidated those observations.
//!
//! Recording is opt-in and owned by the application engine: no tracker is
//! allocated at all unless the host enables it (see
//! `ApplicationEngine::enable_rw_set_tracking`), therefore the default
//! execution path pays neither allocations nor bookkeeping.
//!
//! # Recorded observations
//!
//! * exact reads - including reads that returned no value ([`RwSetTracker::record_absent_read`]).
//!   An absent read is still a dependency: if a later transaction creates that
//!   key, the absence observation is invalidated.
//! * exact writes - `Put` and `Delete` both write; a delete is not a read.
//! * prefix reads - `Find` enumerates a range, so any later write whose key
//!   starts with the scanned prefix invalidates the scan.
//! * notification and log emissions - not conflict keys, but the scheduler uses
//!   them as ordering barriers because events are observable outside the set.
//!
//! # Versions
//!
//! Every tracker carries a `generation` (the version of the state it started
//! from) and a local write clock that stamps each write with a strictly larger
//! version. Reads remember the version they observed, which lets a committed
//! tracker built by [`RwSetTracker::merge_committed`] tell two cases apart:
//!
//! * `read .. committed write` - the read saw the older value, so it is stale
//!   (see [`RwSetTracker::stale_read_keys`]);
//! * `committed write .. read` - the read already observed that write, so it is
//!   still valid and re-execution is unnecessary.
//!
//! Both sides must share a version lineage. The validator stamps each
//! transaction's tracker with `set_generation(committed.write_clock())` before
//! execution, and `merge_committed` advances the committed clock past the
//! merged set.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};

use neo_primitives::UInt256;

/// Keyed fast word-wide hasher builder for [`RwKey`] sets and version maps in
/// speculative execution (per-process random seed blocks offline hash-collision DoS).
#[derive(Clone, Copy, Debug, Default)]
pub struct RwKeyHashBuilder;

const FX_HASH_K: u64 = 0x517c_c1b7_2722_0a95;

fn rw_key_hash_seed() -> u64 {
    use std::hash::BuildHasher as _;
    static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SEED.get_or_init(|| {
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    })
}

/// Keyed word-wide FxHash hasher for [`RwKey`].
#[derive(Debug)]
pub struct RwKeyHasher {
    state: u64,
}

impl Default for RwKeyHasher {
    #[inline]
    fn default() -> Self {
        Self {
            state: rw_key_hash_seed(),
        }
    }
}

impl RwKeyHasher {
    #[inline]
    fn mix_u64(&mut self, word: u64) {
        self.state = (self.state.rotate_left(5) ^ word).wrapping_mul(FX_HASH_K);
    }
}

impl Hasher for RwKeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.state
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            self.mix_u64(u64::from_le_bytes(chunk));
        }
        let mut tail = 0usize;
        if rem.len() >= 4 {
            self.mix_u64(u64::from(u32::from_le_bytes([
                rem[0], rem[1], rem[2], rem[3],
            ])));
            tail += 4;
        }
        if rem.len() - tail >= 2 {
            self.mix_u64(u64::from(u16::from_le_bytes([rem[tail], rem[tail + 1]])));
            tail += 2;
        }
        if rem.len() > tail {
            self.mix_u64(u64::from(rem[tail]));
        }
    }
}

impl BuildHasher for RwKeyHashBuilder {
    type Hasher = RwKeyHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        RwKeyHasher::default()
    }
}

/// Set of state keys using [`RwKeyHashBuilder`].
pub type RwKeySet = HashSet<RwKey, RwKeyHashBuilder>;
/// Map of state keys to observed/written versions using [`RwKeyHashBuilder`].
pub type RwKeyVersionMap = HashMap<RwKey, u64, RwKeyHashBuilder>;

const INLINE_RW_KEY_BYTES: usize = 32;

#[derive(Clone, Debug)]
enum RwKeyData {
    Inline {
        len: u8,
        bytes: [u8; INLINE_RW_KEY_BYTES],
    },
    Heap(Box<[u8]>),
}

impl Default for RwKeyData {
    #[inline]
    fn default() -> Self {
        Self::Inline {
            len: 0,
            bytes: [0u8; INLINE_RW_KEY_BYTES],
        }
    }
}

/// A logical state key.
///
/// Keys up to 32 bytes (all account/balance/contract/hash/tx keys in standard Neo
/// contracts) live inline without heap allocation; larger keys fall back cleanly
/// to a boxed byte slice.
#[derive(Clone, Debug, Default)]
pub struct RwKey(RwKeyData);

impl PartialEq for RwKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for RwKey {}

impl PartialOrd for RwKey {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RwKey {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_bytes().cmp(other.as_bytes())
    }
}

impl std::hash::Hash for RwKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_bytes().hash(state);
    }
}

impl RwKey {
    /// Wraps raw bytes as a key, storing keys `<= 32` bytes inline without allocating
    /// when created from slices or moving an existing vector cleanly.
    #[must_use]
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self::from_vec(bytes.into())
    }

    #[inline]
    fn from_vec(bytes: Vec<u8>) -> Self {
        if bytes.len() <= INLINE_RW_KEY_BYTES {
            let mut inline = [0u8; INLINE_RW_KEY_BYTES];
            inline[..bytes.len()].copy_from_slice(&bytes);
            Self(RwKeyData::Inline {
                len: bytes.len() as u8,
                bytes: inline,
            })
        } else {
            Self(RwKeyData::Heap(bytes.into_boxed_slice()))
        }
    }

    /// Creates a key by copying `bytes`, storing up to 32 bytes inline with zero heap allocation.
    #[must_use]
    #[inline]
    pub fn from_slice(bytes: &[u8]) -> Self {
        if bytes.len() <= INLINE_RW_KEY_BYTES {
            let mut inline = [0u8; INLINE_RW_KEY_BYTES];
            inline[..bytes.len()].copy_from_slice(bytes);
            Self(RwKeyData::Inline {
                len: bytes.len() as u8,
                bytes: inline,
            })
        } else {
            Self(RwKeyData::Heap(bytes.to_vec().into_boxed_slice()))
        }
    }

    /// Creates a 32-byte key directly inline without heap allocation.
    #[must_use]
    #[inline]
    pub const fn from_array_32(bytes: [u8; 32]) -> Self {
        Self(RwKeyData::Inline { len: 32, bytes })
    }

    /// Builds a contract storage key (`contract_id_le || suffix`) inline when
    /// `suffix.len() <= 28`, avoiding any heap allocation on the storage read/write path.
    #[must_use]
    #[inline]
    pub fn from_contract_and_suffix(contract_id: i32, suffix: &[u8]) -> Self {
        if let Some(total) = 4usize.checked_add(suffix.len())
            && total <= INLINE_RW_KEY_BYTES
        {
            let mut inline = [0u8; INLINE_RW_KEY_BYTES];
            inline[..4].copy_from_slice(&contract_id.to_le_bytes());
            inline[4..total].copy_from_slice(suffix);
            return Self(RwKeyData::Inline {
                len: total as u8,
                bytes: inline,
            });
        }
        let mut bytes = Vec::with_capacity(4 + suffix.len());
        bytes.extend_from_slice(&contract_id.to_le_bytes());
        bytes.extend_from_slice(suffix);
        Self(RwKeyData::Heap(bytes.into_boxed_slice()))
    }

    /// Returns the raw key bytes.
    #[must_use]
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            RwKeyData::Inline { len, bytes } => &bytes[..usize::from(*len)],
            RwKeyData::Heap(bytes) => bytes,
        }
    }

    /// Returns the key length in bytes.
    #[must_use]
    #[inline]
    pub fn len(&self) -> usize {
        match &self.0 {
            RwKeyData::Inline { len, .. } => usize::from(*len),
            RwKeyData::Heap(bytes) => bytes.len(),
        }
    }

    /// Returns whether the key has no bytes.
    #[must_use]
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns whether this key starts with `prefix`.
    #[must_use]
    #[inline]
    pub fn starts_with(&self, prefix: &[u8]) -> bool {
        self.as_bytes().starts_with(prefix)
    }

    /// Unwraps the key into its raw bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        match self.0 {
            RwKeyData::Inline { len, bytes } => bytes[..usize::from(len)].to_vec(),
            RwKeyData::Heap(bytes) => bytes.into_vec(),
        }
    }
}

impl AsRef<[u8]> for RwKey {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl From<Vec<u8>> for RwKey {
    #[inline]
    fn from(value: Vec<u8>) -> Self {
        Self::from_vec(value)
    }
}

impl From<&[u8]> for RwKey {
    #[inline]
    fn from(value: &[u8]) -> Self {
        Self::from_slice(value)
    }
}

impl From<&Vec<u8>> for RwKey {
    #[inline]
    fn from(value: &Vec<u8>) -> Self {
        Self::from_slice(value.as_slice())
    }
}

impl From<UInt256> for RwKey {
    #[inline]
    fn from(value: UInt256) -> Self {
        Self::from_array_32(value.to_array())
    }
}

impl From<RwKey> for Vec<u8> {
    fn from(value: RwKey) -> Self {
        value.into_bytes()
    }
}

#[derive(Default)]
struct SortedWriteKeysCache(parking_lot::Mutex<Option<Vec<RwKey>>>);

impl Clone for SortedWriteKeysCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl std::fmt::Debug for SortedWriteKeysCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SortedWriteKeysCache")
    }
}

impl SortedWriteKeysCache {
    fn invalidate(&mut self) {
        *self.0.get_mut() = None;
    }
}

/// Records the read set, write set and dependency versions of one transaction.
///
/// Conflict detection is set based (`HashSet` intersection), so a check costs
/// `O(min(|a|, |b|))` rather than `O(|a| * |b|)` as a `Vec::contains` scan would.
#[derive(Clone, Debug)]
pub struct RwSetTracker {
    read_keys: RwKeySet,
    write_keys: RwKeySet,
    absent_reads: RwKeySet,
    read_prefixes: RwKeySet,
    read_versions: RwKeyVersionMap,
    write_versions: RwKeyVersionMap,
    sorted_writes_cache: SortedWriteKeysCache,
    /// Bitmask of written native contract IDs `-32..=-1` (`bit = (-id - 1)`),
    /// enabling O(1) contract-level prefix conflict rejection without scanning `write_keys`.
    written_native_mask: u32,
    /// Distinct non-native (or `id < -32`) written contract IDs, up to 16 before overflow.
    written_user_contracts: Vec<i32>,
    /// Set if any write key is shorter than 4 bytes or exceeds 16 distinct non-native contracts.
    written_contracts_overflow: bool,
    track_versions: bool,
    generation: u64,
    write_clock: u64,
    access_count: usize,
    /// Keys of `Notify` events emitted during execution.
    pub notify_events: Vec<RwKey>,
    /// Keys of `Log` events emitted during execution.
    pub log_events: Vec<RwKey>,
    /// Gas consumed during execution.
    pub gas_used: i64,
}

impl Default for RwSetTracker {
    fn default() -> Self {
        Self {
            read_keys: RwKeySet::default(),
            write_keys: RwKeySet::default(),
            absent_reads: RwKeySet::default(),
            read_prefixes: RwKeySet::default(),
            read_versions: RwKeyVersionMap::default(),
            write_versions: RwKeyVersionMap::default(),
            sorted_writes_cache: SortedWriteKeysCache::default(),
            written_native_mask: 0,
            written_user_contracts: Vec::new(),
            written_contracts_overflow: false,
            track_versions: true,
            generation: 0,
            write_clock: 0,
            access_count: 0,
            notify_events: Vec::new(),
            log_events: Vec::new(),
            gas_used: 0,
        }
    }
}

impl RwSetTracker {
    /// Creates an empty tracker positioned at generation zero.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Consumes this tracker and returns its owned written-key set without cloning.
    #[inline]
    pub fn into_write_set(self) -> RwKeySet {
        self.write_keys
    }

    /// Creates an empty tracker positioned at the given state generation.
    #[must_use]
    pub fn with_generation(generation: u64) -> Self {
        Self {
            generation,
            write_clock: generation,
            ..Self::default()
        }
    }

    /// Creates a conflict-only tracker that records read/write key sets and
    /// prefix scans without maintaining per-key version maps.
    #[must_use]
    pub fn new_conflict_only(generation: u64) -> Self {
        Self {
            track_versions: false,
            generation,
            write_clock: generation,
            ..Self::default()
        }
    }

    /// Returns whether this tracker operates in conflict-only mode (skipping
    /// per-key version maps, absent-read bookkeeping, and event ordering logs).
    #[must_use]
    #[inline]
    pub fn is_conflict_only(&self) -> bool {
        !self.track_versions
    }

    /// Returns every key read by this transaction, absent reads included.
    #[must_use]
    pub fn read_set(&self) -> &RwKeySet {
        &self.read_keys
    }

    /// Returns every key written by this transaction.
    #[must_use]
    pub fn write_set(&self) -> &RwKeySet {
        &self.write_keys
    }

    /// Returns the reads that observed no stored value.
    #[must_use]
    pub fn absent_read_set(&self) -> &RwKeySet {
        &self.absent_reads
    }

    /// Returns the scanned key prefixes.
    #[must_use]
    pub fn read_prefix_set(&self) -> &RwKeySet {
        &self.read_prefixes
    }

    /// Returns the version each read observed. Tracked keys only.
    #[must_use]
    pub fn read_versions(&self) -> &RwKeyVersionMap {
        &self.read_versions
    }

    /// Returns the version assigned to each write.
    #[must_use]
    pub fn write_versions(&self) -> &RwKeyVersionMap {
        &self.write_versions
    }

    /// Returns the generation this set was produced from.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns the newest version stamped by this tracker.
    ///
    /// The next transaction validated against this set must start from it, so
    /// that the versions of both sides stay comparable.
    #[must_use]
    pub fn write_clock(&self) -> u64 {
        self.write_clock
    }

    /// Positions this set at the given state generation.
    ///
    /// The write clock is raised to at least `generation`, which keeps every
    /// write stamped after the state this tracker started from.
    pub fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
        self.write_clock = self.write_clock.max(generation);
    }

    /// Records a key read that returned a value.
    ///
    /// The first read of a key fixes the version it observed; later reads of the
    /// same key do not move that version.
    pub fn record_read(&mut self, key: impl Into<RwKey>) {
        let key = key.into();
        self.access_count = self.access_count.saturating_add(1);
        if !self.track_versions {
            self.read_keys.insert(key);
            return;
        }
        if self.read_keys.insert(key.clone()) {
            let observed = self
                .write_versions
                .get(&key)
                .copied()
                .unwrap_or(self.generation);
            self.read_versions.insert(key, observed);
        }
    }

    /// Records a key read that returned no value.
    ///
    /// An absent read is a dependency on the *absence* of the key, so a later
    /// transaction creating it conflicts with this one.
    pub fn record_absent_read(&mut self, key: impl Into<RwKey>) {
        let key = key.into();
        if self.track_versions {
            self.absent_reads.insert(key.clone());
        }
        self.record_read(key);
    }

    #[inline]
    fn mark_written_contract(&mut self, key: &RwKey) {
        let bytes = key.as_bytes();
        if bytes.len() < 4 {
            self.written_contracts_overflow = true;
            return;
        }
        let contract_id = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if (-32..=-1).contains(&contract_id) {
            self.written_native_mask |= 1u32 << ((-contract_id - 1) as u32);
        } else if !self.written_contracts_overflow
            && !self.written_user_contracts.contains(&contract_id)
        {
            if self.written_user_contracts.len() < 16 {
                self.written_user_contracts.push(contract_id);
            } else {
                self.written_contracts_overflow = true;
            }
        }
    }

    #[inline]
    fn merge_written_contracts_from(&mut self, other: &Self) {
        self.written_native_mask |= other.written_native_mask;
        if other.written_contracts_overflow {
            self.written_contracts_overflow = true;
        } else if !self.written_contracts_overflow {
            for &contract_id in &other.written_user_contracts {
                if !self.written_user_contracts.contains(&contract_id) {
                    if self.written_user_contracts.len() < 16 {
                        self.written_user_contracts.push(contract_id);
                    } else {
                        self.written_contracts_overflow = true;
                        break;
                    }
                }
            }
        }
    }

    #[inline]
    fn may_have_written_contract(&self, contract_id: i32) -> bool {
        if (-32..=-1).contains(&contract_id) {
            (self.written_native_mask & (1u32 << ((-contract_id - 1) as u32))) != 0
        } else {
            self.written_contracts_overflow || self.written_user_contracts.contains(&contract_id)
        }
    }

    /// Records a key written (created, updated or deleted) by this transaction.
    pub fn record_write(&mut self, key: impl Into<RwKey>) {
        let key = key.into();
        self.access_count = self.access_count.saturating_add(1);
        self.write_clock = self.write_clock.saturating_add(1);
        self.mark_written_contract(&key);
        if self.track_versions {
            self.write_versions.insert(key.clone(), self.write_clock);
        }
        self.write_keys.insert(key);
        self.sorted_writes_cache.invalidate();
    }

    /// Records a prefix scan (`Find`) as a range read.
    ///
    /// The keys the scan actually returned should also be recorded as exact
    /// reads; the prefix only guards against keys created afterwards.
    pub fn record_read_prefix(&mut self, prefix: impl Into<RwKey>) {
        let prefix = prefix.into();
        self.access_count = self.access_count.saturating_add(1);
        self.read_prefixes.insert(prefix);
    }

    /// Records a contract notification key (ordering barrier, not a conflict key).
    pub fn record_notify_event(&mut self, key: impl Into<RwKey>) {
        self.notify_events.push(key.into());
    }

    /// Records a contract log key (ordering barrier, not a conflict key).
    pub fn record_log_event(&mut self, key: impl Into<RwKey>) {
        self.log_events.push(key.into());
    }

    /// Sets the gas consumed during execution.
    pub fn set_gas_used(&mut self, gas: i64) {
        self.gas_used = gas;
    }

    /// Returns whether this tracker recorded any writes.
    #[must_use]
    pub fn has_writes(&self) -> bool {
        !self.write_keys.is_empty()
    }

    /// Returns whether this tracker recorded any reads.
    #[must_use]
    pub fn has_reads(&self) -> bool {
        !self.read_keys.is_empty()
    }

    /// Returns whether any read observed a missing value.
    #[must_use]
    pub fn has_absent_reads(&self) -> bool {
        !self.absent_reads.is_empty()
    }

    /// Returns whether any key range was scanned.
    #[must_use]
    pub fn has_read_prefixes(&self) -> bool {
        !self.read_prefixes.is_empty()
    }

    /// Returns whether any notification or log was emitted.
    #[must_use]
    pub fn has_events(&self) -> bool {
        !self.notify_events.is_empty() || !self.log_events.is_empty()
    }

    /// Returns whether nothing at all was observed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.read_keys.is_empty()
            && self.write_keys.is_empty()
            && self.read_prefixes.is_empty()
            && !self.has_events()
    }

    /// Total number of accesses recorded so far, counting repeated accesses.
    #[must_use]
    pub fn total_accesses(&self) -> usize {
        self.access_count
    }

    /// Returns whether `key` was read by this transaction.
    #[must_use]
    pub fn read(&self, key: &RwKey) -> bool {
        self.read_keys.contains(key)
    }

    /// Returns whether `key` was written by this transaction.
    #[must_use]
    pub fn wrote(&self, key: &RwKey) -> bool {
        self.write_keys.contains(key)
    }

    /// Returns whether any key belonging to `contract_id` was written by this transaction.
    #[must_use]
    pub fn wrote_contract(&self, contract_id: i32) -> bool {
        if self.write_keys.is_empty() {
            return false;
        }
        if (-32..=-1).contains(&contract_id) {
            return (self.written_native_mask & (1u32 << ((-contract_id - 1) as u32))) != 0;
        }
        if !self.written_contracts_overflow {
            return self.written_user_contracts.contains(&contract_id);
        }
        let prefix = contract_id.to_le_bytes();
        self.write_keys
            .iter()
            .any(|key| key.as_bytes().starts_with(&prefix))
    }

    /// Directional conflict check: does anything this tracker writes invalidate
    /// the other tracker?
    ///
    /// * write-write: both write the same key -> conflict;
    /// * write-read: we write what the other reads (exact key or scanned prefix) -> conflict;
    /// * read-write: the other writes what we read -> not our conflict, the
    ///   stale read belongs to the other side.
    #[must_use]
    pub fn conflicts_with(&self, other: &RwSetTracker) -> bool {
        sets_intersect(&self.write_keys, &other.read_keys)
            || sets_intersect(&self.write_keys, &other.write_keys)
            || self.writes_match_prefixes(&other.read_prefixes)
    }

    fn writes_match_prefixes(&self, prefixes: &RwKeySet) -> bool {
        if self.write_keys.is_empty() || prefixes.is_empty() {
            return false;
        }
        // Fast O(|prefixes|) rejection: standard storage prefixes start with the
        // 4-byte little-endian contract ID. If none of the scanned prefixes'
        // contract IDs were written by `self`, no write key can match.
        let any_candidate = prefixes.iter().any(|prefix| {
            let bytes = prefix.as_bytes();
            if bytes.len() < 4 {
                true
            } else {
                let contract_id = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                self.may_have_written_contract(contract_id)
            }
        });
        if !any_candidate {
            return false;
        }
        if self.write_keys.len().saturating_mul(prefixes.len()) <= 256 {
            return prefixes.iter().any(|prefix| {
                self.write_keys
                    .iter()
                    .any(|key| key.starts_with(prefix.as_bytes()))
            });
        }
        let mut cache = self.sorted_writes_cache.0.lock();
        let sorted_writes = cache.get_or_insert_with(|| {
            let mut keys: Vec<RwKey> = self.write_keys.iter().cloned().collect();
            keys.sort_unstable();
            keys
        });
        prefixes
            .iter()
            .any(|prefix| sorted_keys_match_prefix(sorted_writes, prefix.as_bytes()))
    }

    /// Symmetric conflict check between two transaction read-write sets.
    ///
    /// Unlike [`Self::conflicts_with`], a conflict is reported in either
    /// direction, which is what a scheduler needs to tell whether two
    /// transactions may run concurrently at all.
    #[must_use]
    pub fn has_conflict(&self, other: &RwSetTracker) -> bool {
        self.conflicts_with(other) || other.conflicts_with(self)
    }

    /// Returns the reads this tracker made before the committed tracker wrote
    /// the same key - i.e. the observations the committed writes invalidated.
    ///
    /// Keys are only comparable when both trackers share a version lineage:
    /// stamp this tracker with `set_generation(committed.write_clock())` before
    /// execution and keep the committed side up to date with
    /// [`Self::merge_committed`]. Empty means every read still observes the
    /// committed state, so the transaction does not need to be re-executed.
    #[must_use]
    pub fn stale_read_keys(&self, committed: &RwSetTracker) -> Vec<RwKey> {
        let mut stale = Vec::new();
        for (key, observed) in &self.read_versions {
            if let Some(written) = committed.write_versions.get(key)
                && written > observed
            {
                stale.push(key.clone());
            }
        }
        if !self.read_prefixes.is_empty() {
            let mut written_keys: Vec<&[u8]> = committed
                .write_versions
                .iter()
                .filter_map(|(key, written)| (*written > self.generation).then_some(key.as_bytes()))
                .collect();
            written_keys.sort_unstable();
            for prefix in &self.read_prefixes {
                if sorted_keys_match_prefix(&written_keys, prefix.as_bytes()) {
                    stale.push(prefix.clone());
                }
            }
        }
        stale.sort_unstable();
        stale.dedup();
        stale
    }

    /// Returns whether any read is stale against the committed tracker without
    /// allocating, cloning, sorting, or deduplicating keys.
    #[must_use]
    pub fn has_stale_reads(&self, committed: &RwSetTracker) -> bool {
        if committed.write_versions.is_empty() {
            return false;
        }
        if self.read_versions.iter().any(|(key, observed)| {
            committed
                .write_versions
                .get(key)
                .is_some_and(|written| written > observed)
        }) {
            return true;
        }
        if !self.read_prefixes.is_empty() {
            let mut written_keys: Vec<&[u8]> = committed
                .write_versions
                .iter()
                .filter_map(|(key, written)| (*written > self.generation).then_some(key.as_bytes()))
                .collect();
            if written_keys.is_empty() {
                return false;
            }
            written_keys.sort_unstable();
            return self
                .read_prefixes
                .iter()
                .any(|prefix| sorted_keys_match_prefix(&written_keys, prefix.as_bytes()));
        }
        false
    }

    /// Folds another tracker's writes into this one, building the committed
    /// state incrementally during ordered validation.
    ///
    /// The merged write versions are kept, so the next transaction can be
    /// stamped with `set_generation(committed.write_clock())` and compared
    /// against them. Reads of the merged tracker are not extended: the committed
    /// state only needs to answer "which keys changed, and when".
    pub fn merge_committed(&mut self, other: &RwSetTracker) {
        if other.write_keys.is_empty() {
            self.write_clock = self.write_clock.max(other.write_clock);
            self.generation = self.generation.max(other.generation);
            return;
        }
        self.write_keys.reserve(other.write_keys.len());
        if self.track_versions {
            self.write_versions.reserve(other.write_keys.len());
            for key in &other.write_keys {
                let version = other
                    .write_versions
                    .get(key)
                    .copied()
                    .unwrap_or(other.generation);
                let entry = self.write_versions.entry(key.clone()).or_insert(version);
                if version > *entry {
                    *entry = version;
                }
                self.write_keys.insert(key.clone());
            }
        } else {
            for key in &other.write_keys {
                self.write_keys.insert(key.clone());
            }
        }
        self.merge_written_contracts_from(other);
        self.write_clock = self.write_clock.max(other.write_clock);
        self.generation = self.generation.max(other.generation);
        self.sorted_writes_cache.invalidate();
    }

    /// Consumes `other` and folds its write keys and versions into `self`,
    /// moving owned key buffers directly instead of cloning every key twice.
    pub fn merge_committed_owned(&mut self, mut other: Self) {
        if other.write_keys.is_empty() {
            self.write_clock = self.write_clock.max(other.write_clock);
            self.generation = self.generation.max(other.generation);
            return;
        }
        self.merge_written_contracts_from(&other);
        self.write_keys.reserve(other.write_keys.len());
        if self.track_versions {
            self.write_versions.reserve(other.write_keys.len());
            let fallback_version = other.generation;
            for key in other.write_keys.drain() {
                let version = other
                    .write_versions
                    .remove(&key)
                    .unwrap_or(fallback_version);
                let entry = self.write_versions.entry(key.clone()).or_insert(version);
                if version > *entry {
                    *entry = version;
                }
                self.write_keys.insert(key);
            }
        } else {
            for key in other.write_keys.drain() {
                self.write_keys.insert(key);
            }
        }
        self.write_clock = self.write_clock.max(other.write_clock);
        self.generation = self.generation.max(other.generation);
        self.sorted_writes_cache.invalidate();
    }

    /// Clears every observation, keeping the generation this tracker belongs to.
    pub fn clear(&mut self) {
        self.read_keys.clear();
        self.write_keys.clear();
        self.absent_reads.clear();
        self.read_prefixes.clear();
        self.read_versions.clear();
        self.write_versions.clear();
        self.sorted_writes_cache.invalidate();
        self.written_native_mask = 0;
        self.written_user_contracts.clear();
        self.written_contracts_overflow = false;
        self.access_count = 0;
        self.write_clock = self.generation;
        self.notify_events.clear();
        self.log_events.clear();
        self.gas_used = 0;
    }

    /// Reserves read-key capacity to avoid reallocation during execution.
    pub fn reserve_read_capacity(&mut self, additional: usize) {
        self.read_keys.reserve(additional);
        if self.track_versions {
            self.read_versions.reserve(additional);
        }
    }
}

fn sets_intersect(left: &RwKeySet, right: &RwKeySet) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left.len() <= right.len() {
        left.iter().any(|key| right.contains(key))
    } else {
        right.iter().any(|key| left.contains(key))
    }
}

fn sorted_keys_match_prefix<K: AsRef<[u8]>>(sorted_keys: &[K], prefix: &[u8]) -> bool {
    let idx = sorted_keys.partition_point(|key| key.as_ref() < prefix);
    sorted_keys
        .get(idx)
        .is_some_and(|key| key.as_ref().starts_with(prefix))
}

#[cfg(test)]
mod tests;
