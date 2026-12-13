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

/// Fast FNV-1a hasher builder for [`RwKey`] sets and version maps in speculative execution.
#[derive(Clone, Copy, Debug, Default)]
pub struct RwKeyHashBuilder;

/// FNV-1a hasher for [`RwKey`].
#[derive(Debug)]
pub struct RwKeyHasher {
    state: u64,
}

impl Default for RwKeyHasher {
    #[inline]
    fn default() -> Self {
        Self {
            state: 0xcbf2_9ce4_8422_2325,
        }
    }
}

impl Hasher for RwKeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.state
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.state ^= u64::from(byte);
            self.state = self.state.wrapping_mul(0x0100_0000_01b3);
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

/// A logical state key.
///
/// Keys are opaque byte strings: the virtual machine only needs equality and
/// prefix relations, so engine layers decide the encoding (contract storage
/// keys are `contract id || key suffix`).
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RwKey(Vec<u8>);

impl RwKey {
    /// Wraps raw bytes as a key.
    #[must_use]
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }

    /// Returns the raw key bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Returns the key length in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns whether the key has no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns whether this key starts with `prefix`.
    #[must_use]
    pub fn starts_with(&self, prefix: &[u8]) -> bool {
        self.0.starts_with(prefix)
    }

    /// Unwraps the key into its raw bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

impl AsRef<[u8]> for RwKey {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl From<Vec<u8>> for RwKey {
    fn from(value: Vec<u8>) -> Self {
        Self(value)
    }
}

impl From<&[u8]> for RwKey {
    fn from(value: &[u8]) -> Self {
        Self(value.to_vec())
    }
}

impl From<&Vec<u8>> for RwKey {
    fn from(value: &Vec<u8>) -> Self {
        Self(value.clone())
    }
}

impl From<UInt256> for RwKey {
    fn from(value: UInt256) -> Self {
        Self(value.as_bytes().to_vec())
    }
}

impl From<RwKey> for Vec<u8> {
    fn from(value: RwKey) -> Self {
        value.0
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
        self.absent_reads.insert(key.clone());
        self.record_read(key);
    }

    /// Records a key written (created, updated or deleted) by this transaction.
    pub fn record_write(&mut self, key: impl Into<RwKey>) {
        let key = key.into();
        self.access_count = self.access_count.saturating_add(1);
        self.write_clock = self.write_clock.saturating_add(1);
        if self.track_versions {
            self.write_versions.insert(key.clone(), self.write_clock);
        }
        self.write_keys.insert(key);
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
            || writes_match_prefixes(&self.write_keys, &other.read_prefixes)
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
            for prefix in &self.read_prefixes {
                let superseded = committed.write_versions.iter().any(|(key, written)| {
                    *written > self.generation && key.starts_with(prefix.as_bytes())
                });
                if superseded {
                    stale.push(prefix.clone());
                }
            }
        }
        stale.sort();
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
            return self.read_prefixes.iter().any(|prefix| {
                committed.write_versions.iter().any(|(key, written)| {
                    *written > self.generation && key.starts_with(prefix.as_bytes())
                })
            });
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
        self.write_clock = self.write_clock.max(other.write_clock);
        self.generation = self.generation.max(other.generation);
    }

    /// Consumes `other` and folds its write keys and versions into `self`,
    /// moving owned key buffers directly instead of cloning every key twice.
    pub fn merge_committed_owned(&mut self, mut other: Self) {
        if other.write_keys.is_empty() {
            self.write_clock = self.write_clock.max(other.write_clock);
            self.generation = self.generation.max(other.generation);
            return;
        }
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
    }

    /// Clears every observation, keeping the generation this tracker belongs to.
    pub fn clear(&mut self) {
        self.read_keys.clear();
        self.write_keys.clear();
        self.absent_reads.clear();
        self.read_prefixes.clear();
        self.read_versions.clear();
        self.write_versions.clear();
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

fn writes_match_prefixes(writes: &RwKeySet, prefixes: &RwKeySet) -> bool {
    if writes.is_empty() || prefixes.is_empty() {
        return false;
    }
    prefixes
        .iter()
        .any(|prefix| writes.iter().any(|key| key.starts_with(prefix.as_bytes())))
}

#[cfg(test)]
mod tests;
