//! Sharded multi-version in-memory table (`MvMemory`) for Block-STM execution.
//!
//! Stores per-key version histories keyed by `(tx_idx, component_id)` across
//! 32 independently locked shards using `RwKeyHashBuilder`:
//! - Speculative writers publish `(tx_idx, comp_id, MvEntry::Write)` or mark
//!   aborted slots with `MvEntry::Estimate`.
//! - During ordered validation, each accepted (or serially replayed) transaction
//!   commits its authoritative write keys under its owning `component_id` (or
//!   [`REPLAY_COMPONENT_ID`] for serial replays).
//! - Cross-component validation checks exact reads AND prefix scans (`Find`)
//!   against all strictly earlier committed writes whose `component_id` differs
//!   from the reader's component — guaranteeing 100% deterministic equivalence
//!   with canonical serial execution.

use neo_storage::StorageItem;
use neo_vm::{RwKey, RwKeyHashBuilder, RwSetTracker};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const MV_SHARD_COUNT: usize = 32;
const MV_SHARD_MASK: usize = MV_SHARD_COUNT - 1;

/// Synthetic component id assigned to writes produced by serial replay.
///
/// Distinct from every DAG component id (`0..tx_count`), ensuring any later
/// speculative transaction that read a key written by a replay detects the
/// conflict and replays cleanly against the updated state.
pub(crate) const REPLAY_COMPONENT_ID: usize = usize::MAX;

/// One versioned slot inside a key's multi-version bucket.
#[derive(Debug, Clone)]
pub(crate) enum MvEntry {
    /// Speculative or committed value (`None` represents a deletion tombstone).
    Write {
        /// Owning DAG component (or [`REPLAY_COMPONENT_ID`]).
        component_id: usize,
        /// Written value (`None` = deleted).
        value: Option<StorageItem>,
        /// `true` once accepted in block-order validation.
        committed: bool,
    },
    /// Placeholder left after an aborted write so concurrent readers defer instead
    /// of consuming stale pre-abort data.
    Estimate,
}

/// Result of resolving a versioned read strictly before `tx_idx`.
#[derive(Debug, Clone)]
pub enum MvReadOrigin {
    /// No write `< tx_idx` existed; value comes from the pre-block base snapshot.
    Base,
    /// Value originated from transaction `writer_tx` in `component_id`.
    Tx {
        /// Writer transaction index (`< reader tx_idx`).
        writer_tx: usize,
        /// Writer's DAG component id.
        component_id: usize,
    },
    /// An earlier write at `writer_tx` was invalidated and is pending re-execution.
    Estimate {
        /// Aborted writer transaction index (`< reader tx_idx`).
        writer_tx: usize,
    },
}

/// Value plus provenance returned by [`MvMemory::read_before`].
#[derive(Debug, Clone)]
pub struct MvReadResult {
    /// Provenance of the read version.
    pub origin: MvReadOrigin,
    /// Value observed (`Some(Some(item))` = hit, `Some(None)` = tombstone, `None` = fall back to base).
    pub value: Option<Option<StorageItem>>,
}

type MvBucket = Vec<(usize, MvEntry)>;
type MvShard = RwLock<HashMap<RwKey, MvBucket, RwKeyHashBuilder>>;

/// Sharded Block-STM multi-version state and validation index.
pub struct MvMemory {
    shards: [MvShard; MV_SHARD_COUNT],
    /// Bitmask of native contract IDs `-32..=-1` with at least one committed write.
    committed_native_mask: AtomicU32,
    /// Set once any committed write targets a non-native contract ID (or short key).
    committed_non_native: AtomicBool,
    /// Committed write log used exclusively for exact prefix-scan (`Find`) validation.
    committed_writes: RwLock<Vec<(usize, usize, RwKey)>>,
    /// Deferred commutative `i128` deltas (e.g., `GasToken.TotalSupply`, fee burns,
    /// network-fee mints) eliminating pseudo-conflicts on global hot counters.
    commutative_deltas: RwLock<HashMap<RwKey, i128, RwKeyHashBuilder>>,
}

impl std::fmt::Debug for MvMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MvMemory")
            .field("shards", &MV_SHARD_COUNT)
            .field(
                "committed_non_native",
                &self.committed_non_native.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl Default for MvMemory {
    fn default() -> Self {
        Self::new()
    }
}

impl MvMemory {
    /// Creates an empty multi-version memory table with 32 independently locked shards.
    #[must_use]
    pub fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| RwLock::new(HashMap::with_hasher(RwKeyHashBuilder))),
            committed_native_mask: AtomicU32::new(0),
            committed_non_native: AtomicBool::new(false),
            committed_writes: RwLock::new(Vec::new()),
            commutative_deltas: RwLock::new(HashMap::with_hasher(RwKeyHashBuilder)),
        }
    }

    /// Accumulates a commutative `i128` delta (e.g., `GasToken.TotalSupply` burn
    /// or network-fee mint) to be materialized once at block end without causing
    /// cross-component pseudo-conflicts.
    ///
    /// Returns `None` on `i128` overflow so callers fall back fail-closed.
    pub fn add_commutative_delta(&self, key: RwKey, delta: i128) -> Option<i128> {
        let mut guard = self.commutative_deltas.write();
        let entry = guard.entry(key).or_insert(0);
        let next = (*entry).checked_add(delta)?;
        *entry = next;
        Some(next)
    }

    /// Returns the accumulated commutative delta for `key` (`0` if untouched).
    #[must_use]
    pub fn commutative_total(&self, key: &RwKey) -> i128 {
        self.commutative_deltas
            .read()
            .get(key)
            .copied()
            .unwrap_or(0)
    }

    /// Drains all non-zero accumulated commutative deltas for end-of-block materialization.
    pub fn drain_commutative_deltas(&self) -> Vec<(RwKey, i128)> {
        self.commutative_deltas
            .write()
            .drain()
            .filter(|(_, delta)| *delta != 0)
            .collect()
    }

    #[inline]
    fn shard_index(key: &RwKey) -> usize {
        (RwKeyHashBuilder.hash_one(key) as usize) & MV_SHARD_MASK
    }

    /// Reads the latest version written strictly before `tx_idx`.
    #[must_use]
    pub fn read_before(&self, tx_idx: usize, key: &RwKey) -> MvReadResult {
        let shard = self.shards[Self::shard_index(key)].read();
        let Some(bucket) = shard.get(key) else {
            return MvReadResult {
                origin: MvReadOrigin::Base,
                value: None,
            };
        };
        let mut best: Option<&(usize, MvEntry)> = None;
        for entry in bucket {
            if entry.0 < tx_idx {
                best = Some(entry);
            } else {
                break;
            }
        }
        match best {
            None => MvReadResult {
                origin: MvReadOrigin::Base,
                value: None,
            },
            Some((writer_tx, MvEntry::Estimate)) => MvReadResult {
                origin: MvReadOrigin::Estimate {
                    writer_tx: *writer_tx,
                },
                value: None,
            },
            Some((
                writer_tx,
                MvEntry::Write {
                    component_id,
                    value,
                    ..
                },
            )) => MvReadResult {
                origin: MvReadOrigin::Tx {
                    writer_tx: *writer_tx,
                    component_id: *component_id,
                },
                value: Some(value.clone()),
            },
        }
    }

    /// Publishes speculative write values for `(tx_idx, component_id)`.
    pub fn write_speculative(
        &self,
        tx_idx: usize,
        component_id: usize,
        writes: impl IntoIterator<Item = (RwKey, Option<StorageItem>)>,
    ) {
        for (key, value) in writes {
            let mut shard = self.shards[Self::shard_index(&key)].write();
            let bucket = shard.entry(key).or_default();
            upsert_bucket(
                bucket,
                tx_idx,
                MvEntry::Write {
                    component_id,
                    value,
                    committed: false,
                },
            );
        }
    }

    /// Marks entries of `(tx_idx, component_id)` as `Estimate` after an
    /// abort/invalidation so concurrent readers do not rely on stale values.
    ///
    /// Inserts an `Estimate` placeholder when absent, and refuses to overwrite
    /// an already-committed entry or a slot owned by a different component.
    pub fn mark_estimate(&self, tx_idx: usize, component_id: usize, keys: &[RwKey]) {
        for key in keys {
            let mut shard = self.shards[Self::shard_index(key)].write();
            let bucket = shard.entry(key.clone()).or_default();
            match bucket.binary_search_by_key(&tx_idx, |(idx, _)| *idx) {
                Ok(pos) => match &bucket[pos].1 {
                    MvEntry::Write {
                        component_id: existing_comp,
                        committed: false,
                        ..
                    } if *existing_comp == component_id => {
                        bucket[pos].1 = MvEntry::Estimate;
                    }
                    MvEntry::Estimate => {}
                    MvEntry::Write { .. } => {}
                },
                Err(pos) => bucket.insert(pos, (tx_idx, MvEntry::Estimate)),
            }
        }
    }

    /// Records the authoritative committed write set of `(tx_idx, component_id)`
    /// during strict block-order validation.
    ///
    /// Updates sharded buckets and the prefix-scan write log **before**
    /// publishing contract bitmasks with `Release` ordering so concurrent
    /// readers passing the `Acquire` fast-check always observe the writes.
    pub fn commit_rw_set(&self, tx_idx: usize, component_id: usize, rw_set: &RwSetTracker) {
        let writes = rw_set.write_set();
        if writes.is_empty() {
            return;
        }
        let mut native_mask = 0u32;
        let mut non_native = false;
        for key in writes {
            classify_contract_key(key.as_bytes(), &mut native_mask, &mut non_native);
            let mut shard = self.shards[Self::shard_index(key)].write();
            let bucket = shard.entry(key.clone()).or_default();
            upsert_commit_bucket(bucket, tx_idx, component_id);
        }
        {
            let mut log = self.committed_writes.write();
            log.reserve(writes.len());
            for key in writes {
                log.push((tx_idx, component_id, key.clone()));
            }
        }
        if native_mask != 0 {
            self.committed_native_mask
                .fetch_or(native_mask, Ordering::Release);
        }
        if non_native {
            self.committed_non_native.store(true, Ordering::Release);
        }
    }

    /// Records a single committed key write (e.g., `HF_Huyao` persisted transaction state).
    ///
    /// Publishes contract bitmasks with `Release` ordering only after both the
    /// shard bucket and prefix-scan write log are updated.
    pub fn commit_single_key(&self, tx_idx: usize, component_id: usize, key: RwKey) {
        let mut native_mask = 0u32;
        let mut non_native = false;
        classify_contract_key(key.as_bytes(), &mut native_mask, &mut non_native);
        {
            let mut shard = self.shards[Self::shard_index(&key)].write();
            let bucket = shard.entry(key.clone()).or_default();
            upsert_commit_bucket(bucket, tx_idx, component_id);
        }
        self.committed_writes
            .write()
            .push((tx_idx, component_id, key));
        if native_mask != 0 {
            self.committed_native_mask
                .fetch_or(native_mask, Ordering::Release);
        }
        if non_native {
            self.committed_non_native.store(true, Ordering::Release);
        }
    }

    #[inline]
    fn has_foreign_key_conflict(&self, tx_idx: usize, component_id: usize, key: &RwKey) -> bool {
        let shard = self.shards[Self::shard_index(key)].read();
        if let Some(bucket) = shard.get(key) {
            for (writer_tx, entry) in bucket {
                if *writer_tx >= tx_idx {
                    break;
                }
                if let MvEntry::Write {
                    component_id: writer_comp,
                    committed: true,
                    ..
                } = entry
                    && *writer_comp != component_id
                {
                    return true;
                }
            }
        }
        false
    }

    /// Validates that no strictly earlier committed write from a **different**
    /// DAG component (or serial replay) intersects `rw_set`'s exact reads,
    /// exact writes (write-write conflicts such as blind `Put` / `Delete`), or
    /// scanned prefixes (`Find`).
    #[must_use]
    pub fn has_foreign_conflict(
        &self,
        tx_idx: usize,
        component_id: usize,
        rw_set: &RwSetTracker,
    ) -> bool {
        let has_native = self.committed_native_mask.load(Ordering::Acquire) != 0;
        let has_non_native = self.committed_non_native.load(Ordering::Acquire);
        if !has_native && !has_non_native {
            return false;
        }

        // Exact read-write validation against sharded multi-version buckets.
        for key in rw_set.read_set() {
            if self.has_foreign_key_conflict(tx_idx, component_id, key) {
                return true;
            }
        }
        // Exact write-write validation (catches Add+Add, Add+blind Delete, and
        // Update/Delete+blind Put storage-gas divergence where `Put`/`Delete`
        // recorded only `on_write`).
        for key in rw_set.write_set() {
            if self.has_foreign_key_conflict(tx_idx, component_id, key) {
                return true;
            }
        }

        // Prefix-scan (`Find`) validation with O(1) contract-level fast skip and zero allocation.
        let prefixes = rw_set.read_prefix_set();
        if !prefixes.is_empty() {
            let native_mask = self.committed_native_mask.load(Ordering::Acquire);
            let non_native = self.committed_non_native.load(Ordering::Acquire);
            let any_active = prefixes
                .iter()
                .any(|p| prefix_may_match(p.as_bytes(), native_mask, non_native));
            if any_active {
                let log = self.committed_writes.read();
                for (writer_tx, writer_comp, written_key) in log.iter() {
                    if *writer_tx < tx_idx && *writer_comp != component_id {
                        let wbytes = written_key.as_bytes();
                        if prefixes.iter().any(|p| {
                            let pb = p.as_bytes();
                            prefix_may_match(pb, native_mask, non_native) && wbytes.starts_with(pb)
                        }) {
                            return true;
                        }
                    }
                }
            }
        }

        false
    }
}

#[inline]
fn prefix_may_match(pbytes: &[u8], native_mask: u32, non_native: bool) -> bool {
    if pbytes.len() >= 4 {
        let cid = i32::from_le_bytes([pbytes[0], pbytes[1], pbytes[2], pbytes[3]]);
        if (-32..=-1).contains(&cid) {
            (native_mask & (1u32 << ((-cid - 1) as u32))) != 0
        } else {
            non_native
        }
    } else {
        non_native || native_mask != 0
    }
}

#[inline]
fn classify_contract_key(bytes: &[u8], native_mask: &mut u32, non_native: &mut bool) {
    if bytes.len() >= 4 {
        let cid = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if (-32..=-1).contains(&cid) {
            *native_mask |= 1u32 << ((-cid - 1) as u32);
            return;
        }
    }
    *non_native = true;
}

#[inline]
fn upsert_bucket(bucket: &mut MvBucket, tx_idx: usize, entry: MvEntry) {
    match bucket.binary_search_by_key(&tx_idx, |(idx, _)| *idx) {
        Ok(pos) => bucket[pos].1 = entry,
        Err(pos) => bucket.insert(pos, (tx_idx, entry)),
    }
}

/// Marks `(tx_idx, component_id)` committed while preserving any speculative
/// value already stored at `tx_idx` (never clobbering `Some(item)` with `None`).
#[inline]
fn upsert_commit_bucket(bucket: &mut MvBucket, tx_idx: usize, component_id: usize) {
    if bucket.last().is_none_or(|(last_tx, _)| *last_tx < tx_idx) {
        bucket.push((
            tx_idx,
            MvEntry::Write {
                component_id,
                value: None,
                committed: true,
            },
        ));
        return;
    }
    match bucket.binary_search_by_key(&tx_idx, |(idx, _)| *idx) {
        Ok(pos) => match &mut bucket[pos].1 {
            MvEntry::Write {
                component_id: existing_comp,
                committed,
                ..
            } => {
                *existing_comp = component_id;
                *committed = true;
            }
            slot @ MvEntry::Estimate => {
                *slot = MvEntry::Write {
                    component_id,
                    value: None,
                    committed: true,
                };
            }
        },
        Err(pos) => bucket.insert(
            pos,
            (
                tx_idx,
                MvEntry::Write {
                    component_id,
                    value: None,
                    committed: true,
                },
            ),
        ),
    }
}
