//! Memory pool implementation.
//!
//! This module provides memory pool functionality exactly matching C# Neo MemoryPool.
//! Extracted from `neo-core::ledger::memory_pool` preserving all historical behaviors.

// Matches C# using directives exactly:
// using Neo.Network.P2P;
// using Neo.Network.P2P.Payloads;
// using Neo.Persistence;
// using System;
// using System.Collections;
// using System.Collections.Generic;
// using System.Diagnostics.CodeAnalysis;
// using System.Linq;
// using System.Runtime.CompilerServices;
// using System.Threading;

use crate::new_transaction_event_args::NewTransactionEventArgs;
use crate::pool_item::PoolItem;
use crate::transaction_removed_event_args::TransactionRemovedEventArgs;
use neo_ledger::validation::{
    TransactionVerificationContext, verify_transaction_state_dependent,
    verify_transaction_state_independent,
};
use neo_native_contracts::{LedgerContract, PolicyContract};
use neo_primitives::{TransactionRemovalReason, UInt160, UInt256, VerifyResult};
use neo_protocol::hardfork::Hardfork;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::payloads::{Signer, Transaction, conflicts::Conflicts};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_storage::persistence::PersistenceDataCache;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

mod index;
mod quarantine;
mod views;

use index::PoolIndex;
use quarantine::QuarantineHistory;
pub use quarantine::{
    QuarantineConfig, QuarantineError, QuarantineExpiryReview, QuarantineMetadata,
};

/// C# v3.11.2 `MemoryPool.HasCommonSigner`: true when the two signer lists
/// share at least one account.
fn has_common_signer(left: &[Signer], right: &[Signer]) -> bool {
    left.iter()
        .any(|signer| right.iter().any(|other| other.account == signer.account))
}

/// namespace Neo.Ledger -> public class MemoryPool : IReadOnlyCollection<`Transaction`>
/// Allow a reverified transaction to be rebroadcast if it has been this many block times since last broadcast.
const BLOCKS_TILL_REBROADCAST: i32 = 10;

/// C# `MemoryPool.CapacityPerSender`: transactions one account may have in the
/// pool at once. Applied by every new pool unless the embedder overrides it,
/// so a single account cannot fill (or evict better-paying transactions from)
/// the pool.
pub const DEFAULT_MAX_TRANSACTIONS_PER_SENDER: usize = 20;

/// Used to cache verified transactions before being written into the block.
type TransactionAddedCallback = dyn Fn(&MemoryPool, &Transaction) + Send + Sync;
type TransactionRemovedCallback = dyn Fn(&MemoryPool, &TransactionRemovedEventArgs) + Send + Sync;
type TransactionRelayCallback = dyn Fn(&Transaction) + Send + Sync;
type NewTransactionCallback = dyn Fn(&MemoryPool, &mut NewTransactionEventArgs) + Send + Sync;
type AdmissionVerdictCallback = dyn Fn(&Transaction, VerifyResult) + Send + Sync;

fn resolve_time_per_block(
    snapshot: &PersistenceDataCache,
    settings: &ProtocolSettings,
) -> Duration {
    let current_index = LedgerContract::new().current_index(snapshot).unwrap_or(0);
    if !settings.is_hardfork_enabled(Hardfork::HfEchidna, current_index) {
        return settings.time_per_block();
    }

    PolicyContract::get_milliseconds_per_block_snapshot(snapshot).map_or_else(
        || settings.time_per_block(),
        |ms| Duration::from_millis(ms as u64),
    )
}

/// Converts a reverify time limit in milliseconds into the optional budget the
/// reverify loop expects; a non-positive limit disables the budget.
fn reverify_time_budget(limit_ms: f64) -> Option<Duration> {
    if limit_ms <= 0.0 {
        None
    } else {
        Some(Duration::from_secs_f64(limit_ms / 1000.0))
    }
}

/// In-memory pool of transactions awaiting inclusion in a block, mirroring the
/// C# `Neo.Ledger.MemoryPool`. It maintains verified and unverified queues,
/// tracks conflicting transactions, and enforces capacity and sender policies.
pub struct MemoryPool {
    /// Callback invoked to validate a new transaction before adding it to the pool.
    pub new_transaction: Option<Box<NewTransactionCallback>>,

    /// Callback invoked when a transaction is added to the pool.
    pub transaction_added: Option<Box<TransactionAddedCallback>>,

    /// Callback invoked when a transaction (or set of transactions) is removed from the pool.
    pub transaction_removed: Option<Box<TransactionRemovedCallback>>,

    /// Callback invoked when a transaction should be rebroadcast to the network.
    pub transaction_relay: Option<Box<TransactionRelayCallback>>,

    /// Read-only observer fed by [`crate::admission::admit_transaction`].
    admission_verdict: Option<Box<AdmissionVerdictCallback>>,

    pub(crate) _max_milliseconds_to_reverify_tx: f64,
    pub(crate) _max_milliseconds_to_reverify_tx_per_idle: f64,

    verified: PoolIndex,
    unverified: PoolIndex,
    pub(crate) conflicts: HashMap<UInt256, HashSet<UInt256>>,

    pub(crate) verification_context: TransactionVerificationContext,
    pub(crate) quarantine: HashMap<UInt256, QuarantineMetadata>,
    quarantine_history: HashMap<UInt256, QuarantineHistory>,
    pub(crate) quarantine_expiry_reviews: VecDeque<QuarantineExpiryReview>,
    pub(crate) quarantine_config: QuarantineConfig,
    pub(crate) proposal_scan_cursor: Option<PoolItem>,
    #[cfg(test)]
    pub(crate) proposal_last_scan_count: usize,

    /// Maximum number of transactions the pool accepts at once.
    pub capacity: usize,
    max_transactions_per_sender: Option<usize>,
}

impl MemoryPool {
    /// Creates a memory pool using the provided protocol settings.
    pub fn new(settings: &ProtocolSettings) -> Self {
        Self::new_with_time_per_block(settings, settings.time_per_block())
    }

    /// Creates a memory pool using the provided protocol settings and block time.
    pub fn new_with_time_per_block(settings: &ProtocolSettings, time_per_block: Duration) -> Self {
        let capacity = settings.memory_pool_max_transactions as usize;
        let time_per_block_ms = time_per_block.as_secs_f64() * 1000.0;

        Self {
            new_transaction: None,
            transaction_added: None,
            transaction_removed: None,
            transaction_relay: None,
            admission_verdict: None,
            _max_milliseconds_to_reverify_tx: time_per_block_ms / 3.0,
            _max_milliseconds_to_reverify_tx_per_idle: time_per_block_ms / 15.0,
            verified: PoolIndex::with_capacity(capacity),
            unverified: PoolIndex::with_capacity(capacity / 4),
            conflicts: HashMap::with_capacity(capacity / 2),
            verification_context: TransactionVerificationContext::new(),
            quarantine: HashMap::new(),
            quarantine_history: HashMap::new(),
            quarantine_expiry_reviews: VecDeque::new(),
            quarantine_config: QuarantineConfig::default(),
            proposal_scan_cursor: None,
            #[cfg(test)]
            proposal_last_scan_count: 0,
            capacity,
            max_transactions_per_sender: Some(DEFAULT_MAX_TRANSACTIONS_PER_SENDER),
        }
    }

    /// Sets an optional per-sender transaction limit.
    ///
    /// When configured, transactions from the same sender beyond this limit are rejected
    /// with [`VerifyResult::PolicyFail`]. Passing `None` removes the cap, which lets one
    /// account fill the whole pool.
    pub fn set_max_transactions_per_sender(&mut self, limit: Option<usize>) {
        self.max_transactions_per_sender = limit;
    }

    /// Returns the currently configured optional per-sender transaction limit.
    pub fn max_transactions_per_sender(&self) -> Option<usize> {
        self.max_transactions_per_sender
    }

    /// Installs (or with `None` removes) the read-only admission verdict observer.
    ///
    /// Every [`crate::admission::admit_transaction`] verdict is reported to it
    /// while the caller still holds the pool lock, so the observer must be cheap
    /// and must not lock the pool.
    pub fn set_admission_verdict(&mut self, observer: Option<Box<AdmissionVerdictCallback>>) {
        self.admission_verdict = observer;
    }

    pub(crate) fn observe_admission(&self, transaction: &Transaction, verdict: VerifyResult) {
        if let Some(observer) = self.admission_verdict.as_ref() {
            observer(transaction, verdict);
        }
    }

    /// Pre-allocates capacity for expected number of verified transactions.
    /// Call this during initial sync to reduce memory reallocations.
    pub fn reserve_verified(&mut self, additional: usize) {
        let new_capacity = self.verified.len().saturating_add(additional);
        self.verified.reserve(new_capacity.min(self.capacity));
    }

    /// Pre-allocates capacity for expected number of unverified transactions.
    pub fn reserve_unverified(&mut self, additional: usize) {
        let new_capacity = self.unverified.len().saturating_add(additional);
        self.unverified.reserve(new_capacity.min(self.capacity / 4));
    }

    /// private int RebroadcastMultiplierThreshold => Capacity / 10;
    fn rebroadcast_multiplier_threshold(&self) -> i32 {
        i32::try_from(self.capacity)
            .unwrap_or(i32::MAX)
            .saturating_div(10)
    }

    fn check_conflicts(&self, tx: &Transaction) -> Result<Vec<PoolItem>, VerifyResult> {
        let mut to_remove = Vec::new();
        let mut total_conflict_fee = 0i64;
        if tx.sender().is_none() {
            return Ok(to_remove);
        }

        let mut push_unique = |item: &PoolItem| {
            let item_hash = item.transaction.hash();
            if !to_remove
                .iter()
                .any(|existing: &PoolItem| existing.transaction.hash() == item_hash)
            {
                to_remove.push(item.clone());
            }
        };

        if let Some(conflicting_hashes) = self.conflicts.get(&tx.hash()) {
            for hash in conflicting_hashes {
                if let Some(conflict_item) = self.verified.get(hash) {
                    // C# v3.11.2 `CheckConflicts` step 1 matches any common
                    // signer (`HasCommonSigner(tx.Signers, unsortedTx.Tx.Signers)`)
                    // instead of the resolved payer of `tx`.
                    if has_common_signer(tx.signers(), conflict_item.transaction.signers()) {
                        total_conflict_fee += conflict_item.transaction.network_fee();
                    }
                    push_unique(conflict_item);
                }
            }
        }

        for attr in tx.attributes() {
            if let TransactionAttribute::Conflicts(Conflicts { hash }) = attr
                && let Some(conflict_item) = self.verified.get(hash)
            {
                if !has_common_signer(tx.signers(), conflict_item.transaction.signers()) {
                    return Err(VerifyResult::HasConflicts);
                }
                total_conflict_fee += conflict_item.transaction.network_fee();
                push_unique(conflict_item);
            }
        }

        if total_conflict_fee != 0 && total_conflict_fee >= tx.network_fee() {
            return Err(VerifyResult::HasConflicts);
        }

        Ok(to_remove)
    }

    fn register_conflicts(&mut self, tx_hash: UInt256, tx: &Transaction) {
        for attr in tx.attributes() {
            if let TransactionAttribute::Conflicts(Conflicts { hash }) = attr {
                self.conflicts.entry(*hash).or_default().insert(tx_hash);
            }
        }
    }

    fn unregister_conflicts(&mut self, tx_hash: &UInt256, tx: &Transaction) {
        for attr in tx.attributes() {
            if let TransactionAttribute::Conflicts(Conflicts { hash }) = attr
                && let Some(set) = self.conflicts.get_mut(hash)
            {
                set.remove(tx_hash);
                if set.is_empty() {
                    self.conflicts.remove(hash);
                }
            }
        }
    }

    /// Attempts to add a transaction to the mempool, performing full validation.
    ///
    /// # Security
    /// This method performs both state-independent and state-dependent validation
    /// before adding the transaction to the mempool. State-independent validation
    /// includes checks like transaction structure, size limits, script validity,
    /// attribute validity, and other checks that don't require blockchain state.
    pub fn try_add(
        &mut self,
        tx: Transaction,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
    ) -> VerifyResult {
        let hash = match tx.try_hash() {
            Ok(hash) => hash,
            Err(error) => {
                tracing::warn!(
                    target: "neo::mempool",
                    error = %error,
                    "transaction hash computation failed, rejecting mempool insert"
                );
                return VerifyResult::Invalid;
            }
        };

        if let Some(handler) = &self.new_transaction {
            let mut args = NewTransactionEventArgs {
                transaction: tx.clone(),
                snapshot: snapshot.clone(),
                cancel: false,
            };
            handler(self, &mut args);
            if args.cancel {
                return VerifyResult::PolicyFail;
            }
        }

        if self.contains_key(&hash) {
            return VerifyResult::AlreadyInPool;
        }

        // SECURITY FIX: Perform state-independent validation first
        // This validates transaction structure, size limits, script validity,
        // attribute validity, and other checks that don't require blockchain state.
        let state_independent_result = verify_transaction_state_independent(&tx, settings);
        if state_independent_result != VerifyResult::Succeed {
            return state_independent_result;
        }

        let conflicts_to_remove = match self.check_conflicts(&tx) {
            Ok(list) => list,
            Err(result) => return result,
        };

        if let Some(limit) = self.max_transactions_per_sender
            && let Some(sender) = tx.sender()
        {
            let replaced_from_same_sender = conflicts_to_remove
                .iter()
                .filter(|item| item.transaction.sender() == Some(sender))
                .count();
            // Same predicate as `sender_transaction_count - replaced >= limit`,
            // but it stops scanning once the sender is proven over the cap.
            if self.sender_transaction_count_reaches(
                &sender,
                replaced_from_same_sender.saturating_add(limit),
            ) {
                return VerifyResult::PolicyFail;
            }
        }

        let conflict_transactions: Vec<Transaction> = conflicts_to_remove
            .iter()
            .map(|item| item.transaction.as_ref().clone())
            .collect();

        // State-dependent validation (requires blockchain state)
        let result = verify_transaction_state_dependent(
            &tx,
            settings,
            snapshot,
            Some(&self.verification_context),
            &conflict_transactions,
        );
        if result != VerifyResult::Succeed {
            return result;
        }

        let item = PoolItem::new(tx.clone());
        self.verification_context.add_transaction(&tx);
        self.verified.insert(hash, item.clone());
        self.register_conflicts(hash, &tx);

        if !conflicts_to_remove.is_empty() {
            let mut removed_conflicts = Vec::with_capacity(conflicts_to_remove.len());
            for removed_item in conflicts_to_remove {
                let removed_hash = removed_item.transaction.hash();
                if let Some(item) = self.try_remove_verified(removed_hash) {
                    // Extract Arc<Transaction> directly without cloning
                    removed_conflicts.push(Arc::unwrap_or_clone(item.transaction));
                }
            }

            if let Some(handler) = &self.transaction_removed
                && !removed_conflicts.is_empty()
            {
                handler(
                    self,
                    &TransactionRemovedEventArgs {
                        transactions: removed_conflicts,
                        // Conflict evictions, not capacity pressure: the
                        // baseline reported `Conflict` here and the genuine
                        // capacity path below already uses `CapacityExceeded`
                        // (audit D-04, 2026-09-08).
                        reason: TransactionRemovalReason::Conflict,
                    },
                );
            }
        }

        if self.count() > self.capacity {
            let removed = self.remove_over_capacity();
            if let Some(handler) = &self.transaction_removed
                && !removed.is_empty()
            {
                handler(
                    self,
                    &TransactionRemovedEventArgs {
                        transactions: removed,
                        reason: TransactionRemovalReason::CapacityExceeded,
                    },
                );
            }
            if !self.verified.contains_key(&hash) {
                return VerifyResult::OutOfMemory;
            }
        }

        if let Some(handler) = &self.transaction_added {
            handler(self, &tx);
        }

        VerifyResult::Succeed
    }

    /// Removes transactions committed in the provided block, evicts conflicts,
    /// and re-verifies remaining transactions using the per-block time budget.
    pub fn update_pool_for_block_persisted(
        &mut self,
        block: &neo_protocol::payloads::block::Block,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        header_backlog_present: bool,
    ) {
        let mut conflicts: HashMap<UInt256, HashSet<UInt160>> = HashMap::new();
        let mut persisted: HashSet<UInt256> = HashSet::new();

        for tx in &block.transactions {
            persisted.insert(tx.hash());
            if self.try_remove_verified(tx.hash()).is_none() {
                let _ = self.try_remove_unverified(tx.hash());
            }

            let signers: Vec<UInt160> = tx.signers().iter().map(|signer| signer.account).collect();
            if signers.is_empty() {
                continue;
            }

            for attr in tx.attributes() {
                if let TransactionAttribute::Conflicts(Conflicts { hash }) = attr {
                    let entry = conflicts.entry(*hash).or_default();
                    entry.extend(signers.iter().copied());
                }
            }
        }

        let mut conflicting_items = Vec::new();
        if !conflicts.is_empty() || !persisted.is_empty() {
            // C# v3.11.2: the stale scan runs over
            // `_sortedTransactions.Concat(_unverifiedSortedTransactions)`, so
            // unverified transactions conflicting with the persisted block are
            // evicted too, not just verified ones.
            let stale: Vec<UInt256> = self
                .verified
                .by_priority_ascending()
                .chain(self.unverified.by_priority_ascending())
                .filter_map(|item| {
                    let item_hash = item.transaction.hash();
                    let matches_conflict = conflicts.get(&item_hash).is_some_and(|signers| {
                        item.transaction
                            .signers()
                            .iter()
                            .any(|signer| signers.contains(&signer.account))
                    });
                    let matches_persisted = item.transaction.attributes().iter().any(|attr| {
                        matches!(attr, TransactionAttribute::Conflicts(Conflicts { hash }) if persisted.contains(hash))
                    });

                    if matches_conflict || matches_persisted {
                        // Extract Transaction for the event handler
                        conflicting_items.push((*item.transaction).clone());
                        Some(item_hash)
                    } else {
                        None
                    }
                })
                .collect();

            for hash in stale {
                if self.try_remove_verified(hash).is_none() {
                    let _ = self.try_remove_unverified(hash);
                }
            }
        }

        self.invalidate_verified_transactions();

        if !conflicting_items.is_empty()
            && let Some(handler) = &self.transaction_removed
        {
            handler(
                self,
                &TransactionRemovedEventArgs {
                    transactions: conflicting_items,
                    reason: TransactionRemovalReason::Conflict,
                },
            );
        }

        if block.index() > 0 && header_backlog_present {
            return;
        }

        let time_budget = reverify_time_budget(self._max_milliseconds_to_reverify_tx);

        self.reverify_unverified_transactions(
            settings.max_transactions_per_block as usize,
            snapshot,
            settings,
            time_budget,
        );
    }

    /// Clears both verified and unverified sets entirely.
    pub fn invalidate_all_transactions(&mut self) {
        self.verified.clear();
        self.unverified.clear();
        self.conflicts.clear();
        self.verification_context = TransactionVerificationContext::new();
        self.clear_quarantine_state();
    }

    fn remove_quarantine_state(&mut self, hash: &UInt256) {
        self.quarantine.remove(hash);
        self.quarantine_history.remove(hash);
    }

    fn clear_quarantine_state(&mut self) {
        self.quarantine.clear();
        self.quarantine_history.clear();
        self.quarantine_expiry_reviews.clear();
        self.proposal_scan_cursor = None;
    }

    /// Adds a transaction to the unverified set without running admission.
    ///
    /// For transactions restored from the local snapshot at startup: the next
    /// reverify pass decides whether each one belongs in the verified set. A
    /// pool that is already at capacity takes none, and the answer says so.
    pub fn insert_unverified(&mut self, tx: Transaction) -> bool {
        if self.count() >= self.capacity {
            return false;
        }
        let hash = tx.hash();
        let item = PoolItem::new(tx);
        self.unverified.insert(hash, item);
        true
    }

    /// Re-verifies a limited number of unverified transactions, promoting valid ones back into the
    /// verified set. Returns `true` if unverified entries still remain afterwards.
    pub fn reverify_top_unverified_transactions(
        &mut self,
        max_to_verify: usize,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        header_backlog_present: bool,
    ) -> bool {
        if header_backlog_present || max_to_verify == 0 || self.unverified.is_empty() {
            return !self.unverified.is_empty();
        }

        let time_budget = reverify_time_budget(self._max_milliseconds_to_reverify_tx_per_idle);

        self.reverify_unverified_transactions(max_to_verify, snapshot, settings, time_budget)
    }

    fn reverify_unverified_transactions(
        &mut self,
        max_to_verify: usize,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        time_budget: Option<Duration>,
    ) -> bool {
        if max_to_verify == 0 || self.unverified.is_empty() {
            return !self.unverified.is_empty();
        }

        let verify_count = max_to_verify.min(self.unverified.sorted_len());
        if verify_count == 0 {
            return !self.unverified.is_empty();
        }

        let start_instant = Instant::now();

        let candidates: Vec<PoolItem> = self
            .unverified
            .by_priority_descending()
            .take(verify_count)
            .cloned()
            .collect();

        let mut reverified = Vec::with_capacity(candidates.len());
        let mut invalidated = Vec::new();

        for item in candidates {
            if let Some(budget) = time_budget
                && start_instant.elapsed() > budget
            {
                break;
            }

            let hash = item.transaction.hash();
            if !self.unverified.contains_key(&hash) {
                continue;
            }

            let Ok(conflicts) = self.check_conflicts(&item.transaction) else {
                let _ = self.try_remove_unverified(hash);
                invalidated.push(Arc::unwrap_or_clone(item.transaction));
                continue;
            };

            let conflict_txs: Vec<Transaction> = conflicts
                .iter()
                .map(|pool_item| pool_item.transaction.as_ref().clone())
                .collect();

            let verify_result = verify_transaction_state_dependent(
                &item.transaction,
                settings,
                snapshot,
                Some(&self.verification_context),
                &conflict_txs,
            );

            if verify_result == VerifyResult::Succeed {
                self.unverified.remove(&hash);
                self.verified.insert(hash, item.clone());
                self.register_conflicts(hash, &item.transaction);
                self.verification_context.add_transaction(&item.transaction);

                for conflict in conflicts {
                    let conflict_hash = conflict.transaction.hash();
                    if let Some(removed) = self.try_remove_verified(conflict_hash) {
                        invalidated.push(Arc::unwrap_or_clone(removed.transaction));
                    }
                }

                reverified.push(item);
            } else {
                let _ = self.try_remove_unverified(hash);
                invalidated.push(Arc::unwrap_or_clone(item.transaction));
            }
        }

        let now = SystemTime::now();
        let mut blocks_till_rebroadcast = BLOCKS_TILL_REBROADCAST.max(1);
        if self.count() as i32 > self.rebroadcast_multiplier_threshold() {
            let scaled = (BLOCKS_TILL_REBROADCAST as i64)
                .saturating_mul(self.count() as i64)
                .saturating_div(self.rebroadcast_multiplier_threshold() as i64);
            blocks_till_rebroadcast = scaled.clamp(1, i32::MAX as i64) as i32;
        }

        let time_per_block = resolve_time_per_block(snapshot, settings);
        let rebroadcast_duration = time_per_block
            .checked_mul(blocks_till_rebroadcast as u32)
            .unwrap_or_else(|| Duration::from_secs(0));
        let rebroadcast_cutoff = now
            .checked_sub(rebroadcast_duration)
            .unwrap_or(SystemTime::UNIX_EPOCH);

        if !reverified.is_empty() {
            for item in &reverified {
                let hash = item.transaction.hash();
                if let Some(stored) = self.verified.get_mut(&hash)
                    && stored.last_broadcast_timestamp < rebroadcast_cutoff
                {
                    if let Some(relay) = &self.transaction_relay {
                        relay(&stored.transaction);
                    }
                    stored.last_broadcast_timestamp = now;
                }
            }
        }

        if !invalidated.is_empty()
            && let Some(handler) = &self.transaction_removed
        {
            handler(
                self,
                &TransactionRemovedEventArgs {
                    transactions: invalidated,
                    reason: TransactionRemovalReason::NoLongerValid,
                },
            );
        }

        !self.unverified.is_empty()
    }

    fn try_remove_verified(&mut self, hash: UInt256) -> Option<PoolItem> {
        let item = self.verified.remove(&hash)?;
        self.verification_context
            .remove_transaction(&item.transaction);
        self.unregister_conflicts(&hash, &item.transaction);
        self.remove_quarantine_state(&hash);
        Some(item)
    }

    fn try_remove_unverified(&mut self, hash: UInt256) -> Option<PoolItem> {
        let item = self.unverified.remove(&hash)?;
        self.unregister_conflicts(&hash, &item.transaction);
        self.remove_quarantine_state(&hash);
        Some(item)
    }

    pub(crate) fn invalidate_verified_transactions(&mut self) {
        for item in self.verified.drain_by_priority() {
            let hash = item.transaction.hash();
            self.unverified.insert(hash, item);
        }

        self.conflicts.clear();
        self.verification_context = TransactionVerificationContext::new();
    }

    fn remove_over_capacity(&mut self) -> Vec<Transaction> {
        let mut removed = Vec::with_capacity(self.count().saturating_sub(self.capacity));

        while self.count() > self.capacity {
            let candidate_verified = self.verified.lowest().cloned();
            let candidate_unverified = self.unverified.lowest().cloned();

            let choice = match (candidate_verified, candidate_unverified) {
                (Some(v), Some(u)) => {
                    if v.compare_to(&u) != std::cmp::Ordering::Greater {
                        (v, true)
                    } else {
                        (u, false)
                    }
                }
                (Some(v), None) => (v, true),
                (None, Some(u)) => (u, false),
                (None, None) => break,
            };

            let (item, from_verified) = choice;
            let hash = item.transaction.hash();

            if from_verified {
                if let Some(removed_item) = self.try_remove_verified(hash) {
                    removed.push(Arc::unwrap_or_clone(removed_item.transaction));
                }
            } else if let Some(removed_item) = self.try_remove_unverified(hash) {
                removed.push(Arc::unwrap_or_clone(removed_item.transaction));
            }
        }

        removed
    }
}

#[cfg(test)]
mod tests;
