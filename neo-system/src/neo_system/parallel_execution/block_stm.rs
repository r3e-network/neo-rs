//! DAG-partitioned Block-STM transaction loop (`MvMemory` + zero-abort chains).
//!
//! Combines two complementary techniques for Neo N3 mixed and high-contention blocks:
//!
//! 1. **Static conflict-graph DAG partitioning** ([`DagPartition`]): groups
//!    predictably conflicting `GasToken.transfer` / `NeoToken.transfer` chains
//!    (same sender bursts, `A -> B -> C` relays, hot DEX accounts) into ordered
//!    connected components executed sequentially on one worker thread while
//!    disjoint components run in parallel across cores — eliminating the
//!    guaranteed wave aborts and repeated re-executions of naive speculation.
//! 2. **Multi-version memory validation** ([`MvMemory`]): records exact
//!    `(tx_idx, component_id)` committed writes in a 32-shard multi-version
//!    table so any cross-component conflict (e.g., an arbitrary smart contract
//!    mutating `PolicyContract`, deploying a contract at a transfer recipient,
//!    or moving GAS) is detected in block order and replayed canonically.
//!
//! On small blocks dominated by trivial `RET` / direct GAS fast-ops where
//! Rayon wakeup outweighs execution, the scheduler stays on the zero-overhead
//! canonical serial fast path unless forced parallel (`with_force_parallel(true)`).

use std::sync::Arc;
use std::time::Instant;

use neo_execution::LedgerContract;
use neo_execution::application_engine::LedgerTransactionStates;
use neo_execution::ledger::persistence::{
    ApplicationEnginePort, BlockTransactionView, EngineFactory, FaultObservation, LedgerError,
    LedgerResult, MAX_PENDING_FAULT_OBSERVATIONS_PER_BLOCK, NativeCacheHandle, PersistenceStage,
    TransactionLoopContext, TransactionLoopOutcome, TransactionLoopStrategy, execute_serially,
};
use neo_primitives::{UInt256, Verifiable};
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::{RwKey, RwSetTracker, VmState};
use parking_lot::Mutex;
use rayon::prelude::*;

use super::dag_partition::DagPartition;
use super::mv_memory::REPLAY_COMPONENT_ID;
use neo_vm::RwKeyHashBuilder;
use rustc_hash::FxHashMap;
use std::collections::HashMap;

/// Sentinel stored in [`WindowValidationIndex`] when at least two distinct
/// components (or serial replays) have committed writes to the same key.
const MULTIPLE_COMPONENTS: usize = usize::MAX - 1;

/// Lock-free single-threaded validation index used inside `BlockStmTransactionLoop::run_window`.
///
/// Because validation runs strictly in ascending `local_idx = 0..window_len` order on a
/// single thread, every entry already present in `writers` was committed by a strictly
/// earlier transaction (`writer_tx < local_idx`). Tracking either the sole writing component
/// or `MULTIPLE_COMPONENTS` provides O(1) exact read/write conflict checks without
/// sharded `RwLock`s, atomics, or per-key version vectors.
struct WindowValidationIndex {
    writers: HashMap<RwKey, usize, RwKeyHashBuilder>,
    track_prefixes: bool,
    committed_writes_by_contract: FxHashMap<i32, Vec<(usize, RwKey)>>,
    short_committed_writes: Vec<(usize, RwKey)>,
}

impl WindowValidationIndex {
    #[inline]
    fn with_capacity(estimated_keys: usize, track_prefixes: bool) -> Self {
        Self {
            writers: HashMap::with_capacity_and_hasher(estimated_keys, RwKeyHashBuilder),
            track_prefixes,
            committed_writes_by_contract: FxHashMap::default(),
            short_committed_writes: Vec::new(),
        }
    }

    #[inline]
    fn insert_writer(&mut self, key: RwKey, component_id: usize) {
        self.writers
            .entry(key)
            .and_modify(|existing| {
                if *existing != component_id {
                    *existing = MULTIPLE_COMPONENTS;
                }
            })
            .or_insert(component_id);
    }

    #[inline]
    fn push_prefix_write(&mut self, component_id: usize, key: RwKey) {
        let bytes = key.as_bytes();
        if bytes.len() >= 4 {
            let cid = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            self.committed_writes_by_contract
                .entry(cid)
                .or_default()
                .push((component_id, key));
        } else {
            self.short_committed_writes.push((component_id, key));
        }
    }

    #[inline]
    fn commit_rw_set_owned(&mut self, component_id: usize, rw_set: RwSetTracker) {
        let writes = rw_set.into_write_set();
        if writes.is_empty() {
            return;
        }
        self.writers.reserve(writes.len());
        if self.track_prefixes {
            for key in writes {
                self.push_prefix_write(component_id, key.clone());
                self.insert_writer(key, component_id);
            }
        } else {
            for key in writes {
                self.insert_writer(key, component_id);
            }
        }
    }

    #[inline]
    fn commit_single_key(&mut self, component_id: usize, key: RwKey) {
        if self.track_prefixes {
            self.push_prefix_write(component_id, key.clone());
        }
        self.insert_writer(key, component_id);
    }

    #[inline]
    fn has_foreign_key_conflict(&self, component_id: usize, key: &RwKey) -> bool {
        self.writers
            .get(key)
            .is_some_and(|&writer_comp| writer_comp != component_id)
    }

    #[inline]
    fn has_foreign_conflict(&self, component_id: usize, rw_set: &RwSetTracker) -> bool {
        if self.writers.is_empty() {
            return false;
        }
        for key in rw_set.read_set() {
            if self.has_foreign_key_conflict(component_id, key) {
                return true;
            }
        }
        for key in rw_set.write_set() {
            if self.has_foreign_key_conflict(component_id, key) {
                return true;
            }
        }
        let prefixes = rw_set.read_prefix_set();
        if !prefixes.is_empty() {
            for p in prefixes {
                let pb = p.as_bytes();
                if pb.len() >= 4 {
                    let cid = i32::from_le_bytes([pb[0], pb[1], pb[2], pb[3]]);
                    if let Some(bucket) = self.committed_writes_by_contract.get(&cid)
                        && bucket.iter().any(|(writer_comp, written_key)| {
                            *writer_comp != component_id && written_key.as_bytes().starts_with(pb)
                        })
                    {
                        return true;
                    }
                } else {
                    if self
                        .short_committed_writes
                        .iter()
                        .any(|(writer_comp, written_key)| {
                            *writer_comp != component_id && written_key.as_bytes().starts_with(pb)
                        })
                    {
                        return true;
                    }
                    if self.committed_writes_by_contract.values().any(|bucket| {
                        bucket.iter().any(|(writer_comp, written_key)| {
                            *writer_comp != component_id && written_key.as_bytes().starts_with(pb)
                        })
                    }) {
                        return true;
                    }
                }
            }
        }
        false
    }
}
use super::{
    ExecutionStats, MAX_SPECULATION_WINDOW, SPECULATION_GENERATION, SpeculatedTransaction,
    fault_category, flush_pending_window_writes, invalidate_native_caches_if_needed,
    replay_serially, run_tx_serially, stage_fault,
};

/// Default minimum block size above which dynamic DAG Block-STM engages.
const DEFAULT_MIN_BLOCK_STM_TXS: usize = 2;

/// Minimum transaction count required when parallel scheduling is not forced.
const MIN_UNFORCED_PARALLEL_TXS: usize = 12;

/// Minimum non-fast (smart-contract / `NeoToken`) transaction count that
/// justifies waking Block-STM even on blocks shorter than [`MIN_UNFORCED_PARALLEL_TXS`].
const MIN_DYNAMIC_PARALLEL_TXS: usize = 12;

/// Fast-op-dominated blocks at or below this count run faster inline on the
/// caller thread (avoiding Rayon wakeup, overlay, and RwSet overhead).
const INLINE_FAST_OP_THRESHOLD: usize = 48;

/// Static DAG-partitioned Block-STM scheduler implementing [`TransactionLoopStrategy`].
#[derive(Debug)]
pub struct BlockStmTransactionLoop {
    stats: Arc<ExecutionStats>,
    min_transactions: usize,
    force_parallel: bool,
}

impl BlockStmTransactionLoop {
    /// Creates a DAG Block-STM scheduler reporting telemetry to `stats`.
    #[must_use]
    pub fn new(stats: Arc<ExecutionStats>) -> Self {
        Self {
            stats,
            min_transactions: DEFAULT_MIN_BLOCK_STM_TXS,
            force_parallel: false,
        }
    }

    /// Overrides the minimum transaction count required to engage parallel scheduling.
    #[must_use]
    pub fn with_min_transactions(mut self, min_transactions: usize) -> Self {
        self.min_transactions = min_transactions.max(DEFAULT_MIN_BLOCK_STM_TXS);
        self
    }

    /// Bypasses the inline fast-op cost heuristic (useful in tests and benchmarks
    /// evaluating parallel `MvMemory` scheduling on small blocks).
    #[must_use]
    pub fn with_force_parallel(mut self, force: bool) -> Self {
        self.force_parallel = force;
        self
    }

    fn run_serially(
        &self,
        engines: &dyn EngineFactory,
        context: &TransactionLoopContext<'_>,
        states: LedgerTransactionStates,
    ) -> LedgerResult<TransactionLoopOutcome> {
        let started = Instant::now();
        let outcome = execute_serially(engines, context, states);
        self.stats.record_serial_elapsed(started.elapsed());
        self.stats.record_serial_fallback();
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    fn run_window(
        &self,
        engines: &dyn EngineFactory,
        context: &TransactionLoopContext<'_>,
        window_start: usize,
        window_end: usize,
        states: &mut LedgerTransactionStates,
        outcome: &mut TransactionLoopOutcome,
        dropped_faults: &mut u64,
        replay_overlay: &mut Option<Arc<PersistenceDataCache>>,
        replay_port: &mut Option<Box<dyn ApplicationEnginePort>>,
        recorded_block: &mut bool,
    ) -> LedgerResult<bool> {
        let transactions = &context.block.transactions[window_start..window_end];
        let mut partition = DagPartition::analyze(transactions);

        // Cost-aware gate: skip Rayon wakeup + MVCC overlay overhead when the
        // block has no cross-component parallelism, or when a short block lacks
        // multi-contract dynamic work.
        if !self.force_parallel {
            let non_pure_components = partition
                .components
                .iter()
                .filter(|comp| {
                    comp.iter().any(|&i| {
                        !matches!(
                            partition.footprints[i],
                            super::dag_partition::TxFootprint::Pure
                        )
                    })
                })
                .count();
            if partition.components.len() <= 1 || non_pure_components <= 1 {
                return Ok(false);
            }
            let has_multi_dynamic_work = partition.non_fast_count >= MIN_DYNAMIC_PARALLEL_TXS;
            if !has_multi_dynamic_work {
                if transactions.len() < MIN_UNFORCED_PARALLEL_TXS {
                    return Ok(false);
                }
                if transactions.len() <= INLINE_FAST_OP_THRESHOLD
                    && (partition.all_fast_eligible || partition.non_fast_count <= 1)
                {
                    return Ok(false);
                }
            }
        }
        if !*recorded_block {
            super::prewarm::prewarm_block_snapshot(context);
        }

        const CONTRACT_MANAGEMENT_ID: i32 = -1;
        const POLICY_CONTRACT_ID: i32 = -7;
        let policy_clean = !context
            .base_snapshot
            .has_pending_contract_writes(POLICY_CONTRACT_ID);
        let contract_mgmt_clean = !context
            .base_snapshot
            .has_pending_contract_writes(CONTRACT_MANAGEMENT_ID);
        let base_native_entries = context
            .native_cache
            .lock()
            .fork_for_speculation_with_metadata(policy_clean, contract_mgmt_clean);

        let window_len = transactions.len();
        let component_count = partition.components.len();
        let max_workers = rayon::current_num_threads().max(2).min(component_count);

        // Pack disjoint components across Rayon workers so small components share
        // one reused `ApplicationEngine` and `NativeContractsCache` per worker.
        let mut worker_buckets: Vec<Vec<(usize, Vec<usize>)>> =
            (0..max_workers).map(|_| Vec::new()).collect();
        if component_count <= max_workers {
            for (cid, comp) in partition.components.iter_mut().enumerate() {
                worker_buckets[cid].push((cid, std::mem::take(comp)));
            }
        } else {
            // Sort longest chains first (LPT bin-packing) to minimize tail latency.
            let mut comp_order: Vec<(usize, usize)> = partition
                .components
                .iter()
                .enumerate()
                .map(|(cid, comp)| (cid, comp.len()))
                .collect();
            comp_order.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let mut bucket_loads = vec![0usize; max_workers];
            for (cid, clen) in comp_order {
                let target = bucket_loads
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, load)| **load)
                    .map_or(0, |(idx, _)| idx);
                bucket_loads[target] += clen;
                worker_buckets[target].push((cid, std::mem::take(&mut partition.components[cid])));
            }
        }

        let worker_results: Vec<(
            Vec<(usize, usize, Option<SpeculatedTransaction>)>,
            Vec<NativeCacheHandle>,
        )> = worker_buckets
            .into_par_iter()
            .filter(|b| !b.is_empty())
            .map(|bucket| {
                let mut worker_port: Option<Box<dyn ApplicationEnginePort>> = None;
                let mut worker_native_cache: Option<NativeCacheHandle> = None;
                let mut retained_caches: Vec<NativeCacheHandle> = Vec::new();
                let mut executed = Vec::new();
                for (comp_id, comp_txs) in bucket {
                    let is_chain = comp_txs.len() > 1;
                    // For multi-tx chains, maintain a depth-1 `comp_state` cache so
                    // every tx in the chain sees predecessor writes in O(1) while
                    // keeping its own isolated delta overlay for safe partial abort.
                    let comp_state =
                        is_chain.then(|| Arc::new(context.base_snapshot.clone_cache_from_arc()));
                    let mut comp_native_cache: Option<NativeCacheHandle> = if is_chain {
                        Some(Arc::new(Mutex::new(
                            base_native_entries.fork_for_speculation_with_metadata(
                                policy_clean,
                                contract_mgmt_clean,
                            ),
                        )))
                    } else {
                        None
                    };
                    for local_idx in comp_txs {
                        let global_idx = window_start + local_idx;
                        let parent = comp_state.as_ref().unwrap_or(context.base_snapshot);
                        let active_native = if let Some(ref cc) = comp_native_cache {
                            cc
                        } else {
                            worker_native_cache.get_or_insert_with(|| {
                                Arc::new(Mutex::new(
                                    base_native_entries.fork_for_speculation_with_metadata(
                                        policy_clean,
                                        contract_mgmt_clean,
                                    ),
                                ))
                            })
                        };
                        let spec = execute_in_component(
                            engines,
                            context,
                            global_idx,
                            &context.block.transactions[global_idx],
                            parent,
                            comp_state.as_deref(),
                            active_native,
                            &mut worker_port,
                        );
                        executed.push((local_idx, comp_id, spec));
                    }
                    if let Some(cc) = comp_native_cache.take() {
                        retained_caches.push(cc);
                    }
                }
                if let Some(wc) = worker_native_cache.take() {
                    retained_caches.push(wc);
                }
                (executed, retained_caches)
            })
            .collect();

        let mut slots: Vec<Option<(usize, SpeculatedTransaction)>> =
            (0..window_len).map(|_| None).collect();
        let mut worker_caches = Vec::new();
        for (entries, caches) in worker_results {
            worker_caches.extend(caches);
            for (local_idx, comp_id, spec_opt) in entries {
                if let Some(spec) = spec_opt {
                    slots[local_idx] = Some((comp_id, spec));
                }
            }
        }

        if slots.iter().any(Option::is_none) {
            return Ok(false);
        }

        let track_prefixes = slots.iter().any(|s| {
            s.as_ref()
                .is_some_and(|(_, spec)| !spec.execution.rw_set.read_prefix_set().is_empty())
        });
        let mut validation =
            WindowValidationIndex::with_capacity(window_len.saturating_mul(4), track_prefixes);

        if !*recorded_block {
            self.stats.record_speculative_block();
            *recorded_block = true;
        }
        self.stats
            .record_speculative_transactions(u64::try_from(window_len).unwrap_or(u64::MAX));

        // Strict block-order validation and commit via `MvMemory`.
        let block = context.block;
        let block_hash = block.hash();
        let block_height = block.index();
        let fault_limit = context
            .fault_capacity
            .min(MAX_PENDING_FAULT_OBSERVATIONS_PER_BLOCK);
        let mut comp_dirty = vec![false; component_count];
        let mut pending_merges: Vec<Arc<PersistenceDataCache>> = Vec::with_capacity(window_len);
        let mut pending_huyao_states: Vec<(UInt256, VmState)> = Vec::new();

        for (local_idx, slot) in slots.iter_mut().enumerate() {
            let global_idx = window_start + local_idx;
            let tx_hash = context.transaction_hashes[global_idx];
            let transaction = &block.transactions[global_idx];
            let (comp_id, candidate) = slot.take().expect("checked all Some above");

            let conflicted = comp_dirty[comp_id]
                || validation.has_foreign_conflict(comp_id, &candidate.execution.rw_set);

            if conflicted {
                comp_dirty[comp_id] = true;
                flush_pending_window_writes(
                    engines,
                    context.base_snapshot,
                    &mut pending_merges,
                    &mut pending_huyao_states,
                )?;
                self.stats.record_speculative_conflict();
                self.stats.record_speculative_reexecution();

                let mut replay_rw = RwSetTracker::new_conflict_only(SPECULATION_GENERATION);
                let overlay = replay_overlay
                    .get_or_insert_with(|| Arc::new(context.base_snapshot.clone_cache_from_arc()));
                replay_serially(
                    engines,
                    context,
                    overlay,
                    replay_port,
                    global_idx,
                    transaction,
                    &tx_hash,
                    states,
                    &mut replay_rw,
                    outcome,
                    fault_limit,
                    dropped_faults,
                    block_hash,
                    block_height,
                )?;
                validation.commit_rw_set_owned(REPLAY_COMPONENT_ID, replay_rw);
                continue;
            }

            let SpeculatedTransaction {
                overlay,
                port,
                pending_publish,
                execution,
            } = candidate;
            let huyao_enabled = execution.huyao_enabled;
            let unknown_hardfork_fault = execution.unknown_hardfork_fault;
            let receipt = execution.receipt;
            let receipt_vm_state = receipt.vm_state;
            let receipt_exception = receipt.exception.is_some();
            let receipt_gas = receipt.gas_consumed;

            match receipt_vm_state {
                VmState::HALT => {
                    if let Some(publish) = pending_publish {
                        publish();
                    } else if let Some(mut port) = port {
                        port.publish_capture();
                    }
                    if huyao_enabled {
                        states.mark_vm_state_persisted(&tx_hash, receipt_vm_state);
                    } else {
                        states.mark_vm_state(&tx_hash, receipt_vm_state);
                    }
                    if context.detailed {
                        outcome.receipts.push(receipt);
                    }
                    invalidate_native_caches_if_needed(&execution.rw_set, context.native_cache);
                    validation.commit_rw_set_owned(comp_id, execution.rw_set);
                    if huyao_enabled {
                        pending_huyao_states.push((tx_hash, receipt_vm_state));
                        let mut suffix = [0u8; 1 + neo_primitives::UINT256_SIZE];
                        suffix[0] = neo_execution::ledger_contract::PREFIX_TRANSACTION;
                        suffix[1..].copy_from_slice(tx_hash.as_ref());
                        // Record under `REPLAY_COMPONENT_ID` because `comp_state` never received
                        // `HF_Huyao` tx-VMState writes; any later tx (even in the same component)
                        // reading this record or scanning `PREFIX_TRANSACTION` must replay.
                        validation.commit_single_key(
                            REPLAY_COMPONENT_ID,
                            RwKey::from_contract_and_suffix(LedgerContract::ID, &suffix),
                        );
                    }
                    pending_merges.push(overlay);
                }
                VmState::FAULT => {
                    if let Some(hardfork_name) = unknown_hardfork_fault {
                        return Err(LedgerError::UnknownHardforkFault {
                            transaction_hash: tx_hash,
                            hardfork_name,
                        });
                    }
                    if let Some(publish) = pending_publish {
                        publish();
                    } else if let Some(mut port) = port {
                        port.publish_capture();
                    }
                    if huyao_enabled {
                        states.mark_vm_state_persisted(&tx_hash, receipt_vm_state);
                    } else {
                        states.mark_vm_state(&tx_hash, receipt_vm_state);
                    }
                    if context.detailed {
                        outcome.receipts.push(receipt);
                    }
                    if huyao_enabled {
                        pending_huyao_states.push((tx_hash, receipt_vm_state));
                        let mut suffix = [0u8; 1 + neo_primitives::UINT256_SIZE];
                        suffix[0] = neo_execution::ledger_contract::PREFIX_TRANSACTION;
                        suffix[1..].copy_from_slice(tx_hash.as_ref());
                        validation.commit_single_key(
                            REPLAY_COMPONENT_ID,
                            RwKey::from_contract_and_suffix(LedgerContract::ID, &suffix),
                        );
                    }
                    engines.recycle_child_overlay(overlay);
                    stage_fault(
                        &mut outcome.faults,
                        dropped_faults,
                        fault_limit,
                        FaultObservation {
                            transaction_hash: tx_hash,
                            block_height,
                            block_hash,
                            vm_state: VmState::FAULT,
                            category: fault_category(receipt_exception),
                            gas_consumed: receipt_gas,
                        },
                    );
                }
                other => {
                    return Err(LedgerError::UnexpectedVmState {
                        transaction_hash: tx_hash,
                        vm_state: other,
                    });
                }
            }
        }

        flush_pending_window_writes(
            engines,
            context.base_snapshot,
            &mut pending_merges,
            &mut pending_huyao_states,
        )?;

        let post_policy_clean = policy_clean
            && !context
                .base_snapshot
                .has_pending_contract_writes(POLICY_CONTRACT_ID);
        let post_cm_clean = contract_mgmt_clean
            && !context
                .base_snapshot
                .has_pending_contract_writes(CONTRACT_MANAGEMENT_ID);
        if !worker_caches.is_empty() && (post_policy_clean || post_cm_clean) {
            let mut shared = context.native_cache.lock();
            for worker_cache in &worker_caches {
                let guard = worker_cache.lock();
                shared.merge_learned_metadata(&guard, post_policy_clean, post_cm_clean);
            }
        }
        Ok(true)
    }
}

impl TransactionLoopStrategy for BlockStmTransactionLoop {
    fn execute(
        &self,
        engines: &dyn EngineFactory,
        context: &TransactionLoopContext<'_>,
        transaction_states: LedgerTransactionStates,
    ) -> LedgerResult<TransactionLoopOutcome> {
        let transactions = &context.block.transactions;
        let effective_min = if self.force_parallel {
            self.min_transactions
        } else {
            self.min_transactions.max(MIN_DYNAMIC_PARALLEL_TXS)
        };
        if transactions.len() < effective_min {
            return self.run_serially(engines, context, transaction_states);
        }

        let started = Instant::now();
        let tx_count = transactions.len();
        let mut states = transaction_states;
        let mut outcome = TransactionLoopOutcome::default();
        let mut dropped_faults = 0u64;
        let mut replay_overlay: Option<Arc<PersistenceDataCache>> = None;
        let mut replay_port: Option<Box<dyn ApplicationEnginePort>> = None;
        let mut serial_port: Option<Box<dyn ApplicationEnginePort>> = None;
        let mut recorded_block = false;
        let fault_limit = context
            .fault_capacity
            .min(MAX_PENDING_FAULT_OBSERVATIONS_PER_BLOCK);
        let block = context.block;
        let block_hash = block.hash();
        let block_height = block.index();

        for window_start in (0..tx_count).step_by(MAX_SPECULATION_WINDOW) {
            let window_end = (window_start + MAX_SPECULATION_WINDOW).min(tx_count);
            let executed = if window_end - window_start < self.min_transactions {
                false
            } else {
                self.run_window(
                    engines,
                    context,
                    window_start,
                    window_end,
                    &mut states,
                    &mut outcome,
                    &mut dropped_faults,
                    &mut replay_overlay,
                    &mut replay_port,
                    &mut recorded_block,
                )?
            };
            if !executed {
                if window_start == 0 && window_end == tx_count {
                    self.stats.record_parallel_elapsed(started.elapsed());
                    return self.run_serially(engines, context, states);
                }
                let serial_started = Instant::now();
                let overlay = replay_overlay
                    .get_or_insert_with(|| Arc::new(context.base_snapshot.clone_cache_from_arc()));
                for index in window_start..window_end {
                    run_tx_serially(
                        engines,
                        context,
                        overlay,
                        &mut serial_port,
                        index,
                        &block.transactions[index],
                        &context.transaction_hashes[index],
                        &mut states,
                        &mut outcome,
                        fault_limit,
                        &mut dropped_faults,
                        block_hash,
                        block_height,
                    )?;
                }
                self.stats.record_serial_elapsed(serial_started.elapsed());
                self.stats.record_serial_fallback();
            }
        }

        outcome.transaction_states = states;
        outcome.dropped_faults = dropped_faults;
        self.stats.record_parallel_elapsed(started.elapsed());
        Ok(outcome)
    }

    fn on_empty_block_skipped(&self) {
        self.stats.record_serial_fallback();
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_in_component(
    engines: &dyn EngineFactory,
    context: &TransactionLoopContext<'_>,
    tx_index: usize,
    transaction: &neo_protocol::payloads::Transaction,
    parent_snapshot: &Arc<PersistenceDataCache>,
    comp_state: Option<&PersistenceDataCache>,
    native_cache: &NativeCacheHandle,
    worker_port: &mut Option<Box<dyn ApplicationEnginePort>>,
) -> Option<SpeculatedTransaction> {
    let overlay = engines.acquire_child_overlay(parent_snapshot);
    let container: Arc<dyn Verifiable> = Arc::new(BlockTransactionView::new(
        Arc::clone(context.block),
        tx_index,
    ));

    let mut fast_rw = RwSetTracker::new_conflict_only(SPECULATION_GENERATION);
    if let Ok(Some(fast)) = engines.try_execute_direct_fast_op(
        transaction,
        &context.transaction_hashes[tx_index],
        &container,
        &overlay,
        context.block,
        native_cache,
        context.detailed,
        true,
        Some(&mut fast_rw),
    ) {
        if let Some(state) = comp_state
            && fast.vm_state == VmState::HALT
        {
            overlay.copy_dirty_entries_to(state);
        }
        return Some(SpeculatedTransaction {
            overlay,
            port: None,
            pending_publish: fast.pending_publish,
            execution: neo_execution::ledger::persistence::SpeculativeExecution {
                receipt: fast.receipt,
                rw_set: fast_rw,
                huyao_enabled: fast.huyao_enabled,
                unknown_hardfork_fault: None,
            },
        });
    }

    let reused = worker_port.take().and_then(|mut existing| {
        existing
            .try_reset_for_next_speculation_with_cache(
                Arc::clone(&container),
                Arc::clone(&overlay),
                transaction.system_fee(),
                context.seeded,
                native_cache,
            )
            .then_some(existing)
    });
    let mut port = match reused {
        Some(existing) => existing,
        None => {
            if parent_snapshot.has_pending_contract_writes(-1) {
                native_cache.lock().clear_wave_ephemeral_entries();
            }
            engines
                .open_application(
                    container,
                    Arc::clone(&overlay),
                    Arc::clone(context.block),
                    transaction.system_fee(),
                    context.seeded,
                    native_cache,
                )
                .ok()?
        }
    };
    port.enable_rw_set_tracking_conflict_only(SPECULATION_GENERATION);
    port.record_policy_init_reads();
    let script = transaction.script();
    port.load_script_ref(script).ok()?;

    let started = context.profiler.map(|_| Instant::now());
    port.execute_allow_fault_with_script(script);
    if let (Some(profiler), Some(started)) = (context.profiler, started) {
        profiler.record(PersistenceStage::TransactionVm, started.elapsed());
    }
    port.verify_execution().ok()?;

    let execution = port.capture_speculative(context.detailed)?;
    if execution.receipt.vm_state == VmState::HALT {
        const CONTRACT_MANAGEMENT_ID: i32 = -1;
        const POLICY_CONTRACT_ID: i32 = -7;
        if let Some(state) = comp_state {
            overlay.copy_dirty_entries_to(state);
        }
        // Keep the reused worker/component native cache coherent if this HALT
        // mutated ContractManagement or PolicyContract metadata. Global cache
        // invalidation waits for block-order commit in `run_window`.
        if execution.rw_set.wrote_contract(CONTRACT_MANAGEMENT_ID)
            || execution.rw_set.wrote_contract(POLICY_CONTRACT_ID)
        {
            native_cache.lock().invalidate_contract_states();
        }
    }
    let pending_publish = port.take_pending_capture_publisher();
    let port = if pending_publish.is_none() && port.has_pending_capture() {
        Some(port)
    } else {
        *worker_port = Some(port);
        None
    };
    Some(SpeculatedTransaction {
        overlay,
        port,
        pending_publish,
        execution,
    })
}

/// Convenience helper executing one block via [`BlockStmTransactionLoop`].
pub fn block_stm_execute_block(
    engines: &dyn EngineFactory,
    context: &TransactionLoopContext<'_>,
    transaction_states: LedgerTransactionStates,
    stats: &Arc<ExecutionStats>,
) -> LedgerResult<TransactionLoopOutcome> {
    BlockStmTransactionLoop::new(Arc::clone(stats)).execute(engines, context, transaction_states)
}
