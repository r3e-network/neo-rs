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

use crate::mempool::new_transaction_event_args::NewTransactionEventArgs;
use crate::mempool::pool_item::PoolItem;
#[cfg(feature = "quarantine")]
use crate::mempool::pool_item::PriorityKey;
use crate::mempool::transaction_removed_event_args::TransactionRemovedEventArgs;
use neo_execution::ledger::validation::{
    SnapshotValidationCache, TransactionVerificationContext, verify_transaction_state_independent,
};
use neo_execution::{LedgerContract, PolicyContract};
use neo_execution::{NativeContract as _, Notary};
use neo_primitives::{TransactionRemovalReason, UInt160, UInt256, VerifyResult};
use neo_protocol::hardfork::Hardfork;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::payloads::{Signer, Transaction, conflicts::Conflicts};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_storage::persistence::PersistenceDataCache;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
#[cfg(feature = "quarantine")]
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

mod index;
#[cfg(feature = "quarantine")]
mod quarantine;
mod views;

mod maintenance;
use index::PoolIndex;
#[cfg(feature = "quarantine")]
use quarantine::QuarantineHistory;
#[cfg(feature = "quarantine")]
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

/// Default per-sender capacity cap (`MemoryPool::with_max_transactions_per_sender`),
/// available when embedders configure per-account limits so a single account
/// cannot fill or evict better-paying transactions from the pool. Unbounded
/// by default for C# `MemoryPool` parity.
pub const DEFAULT_MAX_TRANSACTIONS_PER_SENDER: usize = 20;

/// Used to cache verified transactions before being written into the block.
type TransactionAddedCallback = dyn Fn(&MemoryPool, &Transaction) + Send + Sync;
type TransactionRemovedCallback = dyn Fn(&MemoryPool, &TransactionRemovedEventArgs) + Send + Sync;
type TransactionRelayCallback = dyn Fn(&Transaction) + Send + Sync;
type NewTransactionCallback = dyn Fn(&MemoryPool, &mut NewTransactionEventArgs) + Send + Sync;
type AdmissionVerdictCallback = dyn Fn(&Transaction, VerifyResult, bool) + Send + Sync;

fn resolve_time_per_block(
    snapshot: &PersistenceDataCache,
    settings: &ProtocolSettings,
) -> Option<Duration> {
    let current_index = LedgerContract::new().current_index(snapshot).ok()?;
    if !settings.is_hardfork_enabled(Hardfork::HfEchidna, current_index) {
        return Some(settings.time_per_block());
    }

    Some(
        PolicyContract::get_milliseconds_per_block_snapshot(snapshot).map_or_else(
            || settings.time_per_block(),
            |ms| Duration::from_millis(ms as u64),
        ),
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

    /// Read-only observer fed by [`crate::mempool::admission::admit_transaction`].
    admission_verdict: Option<Box<AdmissionVerdictCallback>>,

    pub(crate) _max_milliseconds_to_reverify_tx: f64,
    pub(crate) _max_milliseconds_to_reverify_tx_per_idle: f64,

    verified: PoolIndex,
    unverified: PoolIndex,
    pub(crate) conflicts: FxHashMap<UInt256, FxHashSet<UInt256>>,
    unverified_conflicts: FxHashMap<UInt256, FxHashSet<UInt256>>,
    sender_counts: FxHashMap<UInt160, usize>,

    pub(crate) verification_context: TransactionVerificationContext,
    #[cfg(feature = "quarantine")]
    pub(crate) quarantine: FxHashMap<UInt256, QuarantineMetadata>,
    #[cfg(feature = "quarantine")]
    quarantine_history: FxHashMap<UInt256, QuarantineHistory>,
    #[cfg(feature = "quarantine")]
    pub(crate) quarantine_expiry_reviews: VecDeque<QuarantineExpiryReview>,
    #[cfg(feature = "quarantine")]
    pub(crate) quarantine_config: QuarantineConfig,
    #[cfg(feature = "quarantine")]
    pub(crate) proposal_scan_cursor: Option<PriorityKey>,
    #[cfg(feature = "quarantine")]
    pub(crate) quarantine_revision: u64,
    #[cfg(all(test, feature = "quarantine"))]
    pub(crate) proposal_last_scan_count: usize,

    /// Maximum number of transactions the pool accepts at once.
    pub capacity: usize,
    max_transactions_per_sender: Option<usize>,
    /// Local adaptive spam-defense fee floor multiplier in basis points (`10_000` = `1.0x`).
    ai_fee_floor_bps: u32,
    /// Dynamic RBF conflict replacement minimum fee bump in basis points (`0` = exact C# parity).
    ai_min_replacement_bump_bps: u32,
    /// Dynamic capacity-boundary eviction minimum fee-per-byte bump in basis points (`0` = exact C# parity).
    ai_min_eviction_bump_bps: u32,
    /// Optional dynamic per-sender pending transaction cap layered atop `max_transactions_per_sender`.
    ai_max_transactions_per_sender: Option<usize>,
    /// Rolling per-sender micro-fee-escalation & micro-RBF churn detector.
    fee_escalation: crate::mempool::fee_escalation::FeeEscalationDetector,
    /// Optional shared pre-consensus anomaly firewall enforced on direct `MemoryPool` calls.
    tx_firewall: Option<Arc<crate::mempool::TxAnomalyFirewall>>,
    witness_tickets: crate::mempool::witness_ticket::WitnessTicketCache,
    /// View-scoped read-only snapshot validation cache keyed by
    /// `(immutable_backing_view, settings_fingerprint)`. Automatically
    /// invalidated whenever the pinned snapshot advances, a mutated overlay is
    /// supplied, or validation-relevant `ProtocolSettings` change.
    cached_snapshot_validation: Option<CachedSnapshotValidation>,
}

type CachedSnapshotValidation = (
    (usize, u64),
    (u32, u32, u32, u64),
    neo_execution::ledger::SnapshotValidationCache,
);

/// Computes an exact fingerprint of every `ProtocolSettings` field consumed by
/// [`neo_execution::ledger::SnapshotValidationCache`].
#[inline]
fn snapshot_validation_settings_key(settings: &ProtocolSettings) -> (u32, u32, u32, u64) {
    let mut hf_hash: u64 = 0xcbf2_9ce4_8422_2325;
    for hf in neo_primitives::Hardfork::all() {
        hf_hash ^= u64::from(hf.to_byte()) + 1;
        hf_hash = hf_hash.wrapping_mul(0x0000_0100_0000_01b3);
        let packed = settings
            .hardforks
            .get(&hf)
            .map_or(u64::MAX, |&height| u64::from(height));
        hf_hash ^= packed;
        hf_hash = hf_hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (
        settings.network,
        settings.max_valid_until_block_increment,
        settings.max_traceable_blocks,
        hf_hash,
    )
}

impl std::fmt::Debug for MemoryPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("MemoryPool");
        s.field("verified", &self.verified.len())
            .field("unverified", &self.unverified.len())
            .field("capacity", &self.capacity);
        #[cfg(feature = "quarantine")]
        s.field("quarantined", &self.quarantine.len());
        s.finish_non_exhaustive()
    }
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
            // Cap initial HashMap preallocation so empty/small mempools do not
            // fault tens of megabytes at node startup while keeping `self.capacity`
            // as the logical upper bound.
            verified: PoolIndex::with_capacity(capacity.min(256)),
            unverified: PoolIndex::with_capacity((capacity / 4).min(64)),
            conflicts: FxHashMap::with_capacity_and_hasher(
                (capacity / 2).min(128),
                Default::default(),
            ),
            unverified_conflicts: FxHashMap::with_capacity_and_hasher(
                (capacity / 8).min(64),
                Default::default(),
            ),
            sender_counts: FxHashMap::with_capacity_and_hasher(
                (capacity / 2).min(128),
                Default::default(),
            ),
            verification_context: TransactionVerificationContext::new(),
            #[cfg(feature = "quarantine")]
            quarantine: FxHashMap::default(),
            #[cfg(feature = "quarantine")]
            quarantine_history: FxHashMap::default(),
            #[cfg(feature = "quarantine")]
            quarantine_expiry_reviews: VecDeque::new(),
            #[cfg(feature = "quarantine")]
            quarantine_config: QuarantineConfig::default(),
            #[cfg(feature = "quarantine")]
            proposal_scan_cursor: None,
            #[cfg(feature = "quarantine")]
            quarantine_revision: 0,
            #[cfg(all(test, feature = "quarantine"))]
            proposal_last_scan_count: 0,
            capacity,
            max_transactions_per_sender: None,
            ai_fee_floor_bps: 10_000,
            ai_min_replacement_bump_bps: 0,
            ai_min_eviction_bump_bps: 0,
            ai_max_transactions_per_sender: None,
            fee_escalation: crate::mempool::fee_escalation::FeeEscalationDetector::new(),
            tx_firewall: None,
            witness_tickets: crate::mempool::witness_ticket::WitnessTicketCache::new(
                capacity.max(1),
            ),
            cached_snapshot_validation: None,
        }
    }

    /// Returns the epoch-scoped verified-witness ticket cache maintained alongside `verified`.
    #[must_use]
    pub fn witness_tickets(&self) -> &crate::mempool::witness_ticket::WitnessTicketCache {
        &self.witness_tickets
    }

    /// Advances the witness-ticket policy epoch, invalidating prior tickets in O(1).
    pub fn advance_witness_ticket_epoch(&self, new_epoch: u64) {
        self.witness_tickets.advance_epoch(new_epoch);
    }

    /// Looks up a valid verified-witness credential for `(tx_hash, policy_epoch, height)`.
    #[must_use]
    pub fn lookup_witness_ticket(
        &self,
        tx_hash: &UInt256,
        policy_epoch: u64,
        current_height: u32,
    ) -> Option<crate::mempool::witness_ticket::VerifiedWitnessTicket> {
        self.witness_tickets
            .get_valid(tx_hash, policy_epoch, current_height)
    }

    pub(super) fn record_verified_witness_ticket(&self, tx: &Transaction) {
        self.record_verified_witness_ticket_parts(tx.hash(), tx.valid_until_block());
    }

    #[inline]
    fn record_verified_witness_ticket_parts(&self, tx_hash: UInt256, valid_until_block: u32) {
        self.witness_tickets
            .insert_for_current_epoch(tx_hash, valid_until_block);
    }

    /// Sets an optional per-sender transaction limit.
    ///
    /// When configured, transactions from the same sender beyond this limit are rejected
    /// with [`VerifyResult::PolicyFail`]. Passing `None` removes the cap, which lets one
    /// account fill the whole pool.
    pub fn set_max_transactions_per_sender(&mut self, limit: Option<usize>) {
        self.max_transactions_per_sender = limit;
    }

    /// Returns the local adaptive unconfirmed fee-floor multiplier in basis points (`10_000` = `1.0x`).
    #[must_use]
    pub const fn ai_fee_floor_bps(&self) -> u32 {
        self.ai_fee_floor_bps
    }

    /// Returns the current revision counter for local quarantine mutations.
    #[cfg(feature = "quarantine")]
    #[must_use]
    pub const fn quarantine_revision(&self) -> u64 {
        self.quarantine_revision
    }

    /// Returns the current revision counter for local quarantine mutations (`0` when disabled).
    #[cfg(not(feature = "quarantine"))]
    #[must_use]
    pub const fn quarantine_revision(&self) -> u64 {
        0
    }

    /// Returns `true` only when runtime quarantine filtering is actually active.
    #[cfg(feature = "quarantine")]
    #[must_use]
    pub const fn is_automatic_quarantine_enabled(&self) -> bool {
        self.quarantine_config.automatic_enabled
    }

    /// Returns `true` only when runtime quarantine filtering is actually active.
    #[cfg(not(feature = "quarantine"))]
    #[must_use]
    pub const fn is_automatic_quarantine_enabled(&self) -> bool {
        false
    }

    /// Updates the local adaptive unconfirmed fee-floor multiplier, clamped strictly to `10_000..=50_000`.
    pub fn set_ai_fee_floor_bps(&mut self, bps: u32) -> u32 {
        let clamped = bps.clamp(10_000, 50_000);
        self.ai_fee_floor_bps = clamped;
        clamped
    }

    /// Activates dynamic anti-churn hysteresis against incremental fee-bump sorting DoS.
    ///
    /// Clamps `min_bump_bps` to `0..=5_000` (50% max) and applies it to both
    /// `Conflicts` replacements and full-pool capacity evictions. Baseline default is `0`.
    pub fn set_ai_anti_churn_policy(
        &mut self,
        min_bump_bps: u32,
        max_txs_per_sender: Option<usize>,
    ) {
        let clamped = min_bump_bps.min(5_000);
        self.ai_min_replacement_bump_bps = clamped;
        self.ai_min_eviction_bump_bps = clamped;
        self.ai_max_transactions_per_sender = max_txs_per_sender.map(|n| n.max(1));
    }

    /// Clears dynamic anti-churn hysteresis, restoring exact C# `v3.11.3` `+1` datoshi baseline.
    pub fn clear_ai_anti_churn_policy(&mut self) {
        self.ai_min_replacement_bump_bps = 0;
        self.ai_min_eviction_bump_bps = 0;
        self.ai_max_transactions_per_sender = None;
    }

    /// Returns the currently active dynamic anti-churn fee-bump hysteresis in basis points.
    #[must_use]
    pub const fn ai_anti_churn_bump_bps(&self) -> u32 {
        self.ai_min_replacement_bump_bps
    }

    /// Returns `(micro_bump_total, conflict_replacements_total, active_bump_bps, pending_offenders)`.
    pub fn drain_fee_escalation_telemetry(&mut self) -> (u64, u64, u32, Vec<UInt160>) {
        let (micro_bumps, replacements) = self.fee_escalation.totals();
        let offenders = self.fee_escalation.drain_offending_senders();
        (
            micro_bumps,
            replacements,
            self.ai_min_replacement_bump_bps,
            offenders,
        )
    }

    /// Returns the currently configured optional per-sender transaction limit.
    pub fn max_transactions_per_sender(&self) -> Option<usize> {
        self.max_transactions_per_sender
    }

    /// Returns the per-sender cap used for admission, including any temporary policy.
    #[must_use]
    pub fn effective_sender_limit(&self) -> Option<usize> {
        match (
            self.max_transactions_per_sender,
            self.ai_max_transactions_per_sender,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Attaches (or removes with `None`) a shared [`TxAnomalyFirewall`] enforced on
    /// direct `try_add` and `reverify_unverified_transactions` calls.
    pub fn set_tx_firewall(&mut self, firewall: Option<Arc<crate::mempool::TxAnomalyFirewall>>) {
        self.tx_firewall = firewall;
    }

    pub(crate) fn shares_tx_firewall(
        &self,
        firewall: &Arc<crate::mempool::TxAnomalyFirewall>,
    ) -> bool {
        self.tx_firewall
            .as_ref()
            .is_some_and(|installed| Arc::ptr_eq(installed, firewall))
    }

    /// Installs (or with `None` removes) the read-only admission verdict observer.
    ///
    /// Every [`crate::mempool::admission::admit_transaction`] verdict is reported to it
    /// while the caller still holds the pool lock, so the observer must be cheap
    /// and must not lock the pool.
    pub fn set_admission_verdict(&mut self, observer: Option<Box<AdmissionVerdictCallback>>) {
        self.admission_verdict = observer;
    }

    pub(crate) fn observe_admission(
        &self,
        transaction: &Transaction,
        verdict: VerifyResult,
        sender_witness_verified: bool,
    ) {
        if let Some(observer) = self.admission_verdict.as_ref() {
            observer(transaction, verdict, sender_witness_verified);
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
            .max(1)
    }

    fn check_conflicts(&self, tx: &Transaction) -> Result<(Vec<PoolItem>, usize), VerifyResult> {
        const MAX_CONFLICTS_PER_TARGET: usize = 256;
        let mut to_remove = Vec::new();
        let mut total_conflict_fee = 0i64;
        let mut common_signer_removals = 0usize;
        if tx.sender().is_none() {
            return Ok((to_remove, 0));
        }

        let mut seen_hashes: Option<FxHashSet<UInt256>> = None;
        fn push_unique_item(
            to_remove: &mut Vec<PoolItem>,
            seen_hashes: &mut Option<FxHashSet<UInt256>>,
            common_signer_removals: &mut usize,
            item: &PoolItem,
            has_common: bool,
        ) {
            let item_hash = item.priority.hash;
            if let Some(seen) = seen_hashes.as_mut() {
                if seen.insert(item_hash) {
                    if has_common {
                        *common_signer_removals += 1;
                    }
                    to_remove.push(item.clone());
                }
                return;
            }
            if !to_remove
                .iter()
                .any(|existing: &PoolItem| existing.priority.hash == item_hash)
            {
                if has_common {
                    *common_signer_removals += 1;
                }
                to_remove.push(item.clone());
                if to_remove.len() >= 4 {
                    *seen_hashes = Some(
                        to_remove
                            .iter()
                            .map(|existing| existing.priority.hash)
                            .collect(),
                    );
                }
            }
        }

        if let Ok(tx_hash) = tx.try_hash()
            && let Some(conflicting_hashes) = self.conflicts.get(&tx_hash)
        {
            for hash in conflicting_hashes {
                if let Some(conflict_item) = self.verified.get(hash) {
                    // C# v3.11.2 `CheckConflicts` step 1 matches any common
                    // signer (`HasCommonSigner(tx.Signers, unsortedTx.Tx.Signers)`)
                    // instead of the resolved payer of `tx`.
                    let has_common =
                        has_common_signer(tx.signers(), conflict_item.transaction.signers());
                    if has_common {
                        total_conflict_fee = total_conflict_fee
                            .saturating_add(conflict_item.transaction.network_fee());
                    }
                    push_unique_item(
                        &mut to_remove,
                        &mut seen_hashes,
                        &mut common_signer_removals,
                        conflict_item,
                        has_common,
                    );
                }
            }
        }

        for attr in tx.attributes() {
            if let TransactionAttribute::Conflicts(Conflicts { hash }) = attr {
                if let Some(set) = self.conflicts.get(hash) {
                    let remaining = set
                        .iter()
                        .filter(|h| !to_remove.iter().any(|item| &item.priority.hash == *h))
                        .count();
                    if remaining >= MAX_CONFLICTS_PER_TARGET {
                        let incoming_priority = crate::mempool::pool_item::PriorityKey::from_tx(tx);
                        let victim = set
                            .iter()
                            .filter_map(|h| {
                                if to_remove.iter().any(|item| &item.priority.hash == h) {
                                    return None;
                                }
                                let item = self.verified.get(h)?;
                                if item.priority >= incoming_priority {
                                    return None;
                                }
                                let has_common =
                                    has_common_signer(tx.signers(), item.transaction.signers());
                                Some((has_common, item))
                            })
                            .min_by(|(a_common, a_item), (b_common, b_item)| {
                                a_item
                                    .priority
                                    .cmp(&b_item.priority)
                                    .then_with(|| b_common.cmp(a_common))
                            });
                        let Some((has_common, victim_item)) = victim else {
                            return Err(VerifyResult::HasConflicts);
                        };
                        if has_common {
                            total_conflict_fee = total_conflict_fee
                                .saturating_add(victim_item.transaction.network_fee());
                        }
                        push_unique_item(
                            &mut to_remove,
                            &mut seen_hashes,
                            &mut common_signer_removals,
                            victim_item,
                            has_common,
                        );
                    }
                }
                if let Some(conflict_item) = self.verified.get(hash) {
                    if !has_common_signer(tx.signers(), conflict_item.transaction.signers()) {
                        return Err(VerifyResult::HasConflicts);
                    }
                    total_conflict_fee =
                        total_conflict_fee.saturating_add(conflict_item.transaction.network_fee());
                    push_unique_item(
                        &mut to_remove,
                        &mut seen_hashes,
                        &mut common_signer_removals,
                        conflict_item,
                        true,
                    );
                }
            }
        }

        if total_conflict_fee != 0 && total_conflict_fee >= tx.network_fee() {
            return Err(VerifyResult::HasConflicts);
        }

        // Dynamic anti-churn hysteresis (inert at default 0 bps for C# v3.11.3 parity).
        if self.ai_min_replacement_bump_bps > 0 && total_conflict_fee > 0 {
            let min_bump = ((i128::from(total_conflict_fee)
                * i128::from(self.ai_min_replacement_bump_bps)
                + 9_999)
                / 10_000)
                .max(1) as i64;
            if tx.network_fee() < total_conflict_fee.saturating_add(min_bump) {
                return Err(VerifyResult::PolicyFail);
            }
        }

        Ok((to_remove, common_signer_removals))
    }

    fn register_conflicts(&mut self, tx_hash: UInt256, tx: &Transaction) {
        Self::register_conflicts_in(&mut self.conflicts, tx_hash, tx);
    }

    fn register_unverified_conflicts(&mut self, tx_hash: UInt256, tx: &Transaction) {
        Self::register_conflicts_in(&mut self.unverified_conflicts, tx_hash, tx);
    }

    fn register_conflicts_in(
        map: &mut FxHashMap<UInt256, FxHashSet<UInt256>>,
        tx_hash: UInt256,
        tx: &Transaction,
    ) {
        for attr in tx.attributes() {
            if let TransactionAttribute::Conflicts(Conflicts { hash }) = attr {
                map.entry(*hash).or_default().insert(tx_hash);
            }
        }
    }

    fn unregister_conflicts(&mut self, tx_hash: &UInt256, tx: &Transaction) {
        Self::unregister_conflicts_in(&mut self.conflicts, tx_hash, tx);
    }

    fn unregister_unverified_conflicts(&mut self, tx_hash: &UInt256, tx: &Transaction) {
        Self::unregister_conflicts_in(&mut self.unverified_conflicts, tx_hash, tx);
    }

    fn unregister_conflicts_in(
        map: &mut FxHashMap<UInt256, FxHashSet<UInt256>>,
        tx_hash: &UInt256,
        tx: &Transaction,
    ) {
        for attr in tx.attributes() {
            if let TransactionAttribute::Conflicts(Conflicts { hash }) = attr
                && let Some(set) = map.get_mut(hash)
            {
                set.remove(tx_hash);
                if set.is_empty() {
                    map.remove(hash);
                }
            }
        }
    }

    /// Returns the effective sender for policy/rate-limit/blacklist attribution.
    ///
    /// For `NotaryAssisted` transactions whose primary sender is the `Notary`
    /// native contract, attributes the transaction to the payer (`signers[1]`).
    #[must_use]
    pub fn effective_sender(tx: &Transaction) -> Option<UInt160> {
        let primary = tx.sender()?;
        if primary == Notary::new().hash()
            && tx
                .attributes()
                .iter()
                .any(|attr| matches!(attr, TransactionAttribute::NotaryAssisted(_)))
            && let Some(payer) = tx.signers().get(1)
        {
            return Some(payer.account);
        }
        Some(primary)
    }

    fn add_sender_count(&mut self, tx: &Transaction) {
        if let Some(sender) = Self::effective_sender(tx) {
            *self.sender_counts.entry(sender).or_insert(0) += 1;
        }
    }

    fn sub_sender_count(&mut self, tx: &Transaction) {
        if let Some(sender) = Self::effective_sender(tx)
            && let Some(count) = self.sender_counts.get_mut(&sender)
        {
            *count -= 1;
            if *count == 0 {
                self.sender_counts.remove(&sender);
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
        self.try_add_inner(tx, snapshot, settings, false, None, None, false)
            .0
    }

    /// Attempts to add a transaction whose state-independent checks (structure,
    /// script, and standard-witness signatures) already passed in [`crate::mempool::TransactionRouter`].
    pub fn try_add_preverified(
        &mut self,
        tx: Transaction,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
    ) -> VerifyResult {
        self.try_add_inner(tx, snapshot, settings, true, None, None, false)
            .0
    }

    /// Attempts to add a preverified transaction carrying pre-classified standard
    /// witness results from [`crate::mempool::TransactionRouter`].
    pub fn try_add_preverified_classified(
        &mut self,
        tx: Transaction,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        classified: Option<&[neo_execution::ledger::StandardWitnessVerification]>,
    ) -> VerifyResult {
        self.try_add_inner(tx, snapshot, settings, true, None, classified, false)
            .0
    }

    pub(crate) fn try_add_admitted(
        &mut self,
        tx: Transaction,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        preverified: bool,
        prefetched_presence: Option<neo_execution::TransactionPresence>,
        preclassified: Option<&[neo_execution::ledger::StandardWitnessVerification]>,
        firewall_checked: bool,
    ) -> (VerifyResult, bool) {
        self.try_add_inner(
            tx,
            snapshot,
            settings,
            preverified,
            prefetched_presence,
            preclassified,
            firewall_checked,
        )
    }

    /// Capture the pool inputs for a read-only admission check. Call
    /// [`TransactionPreflight::verify`] after releasing the pool mutex.
    /// The caller checks its firewall separately. Admission callbacks are
    /// deliberately skipped since they can have side effects.
    pub fn prepare_preflight<'tx>(
        &self,
        tx: &'tx Transaction,
    ) -> Result<TransactionPreflight<'tx>, VerifyResult> {
        let hash = tx.try_hash().map_err(|_| VerifyResult::Invalid)?;
        Ok(TransactionPreflight {
            tx,
            plan: self.admission_plan(tx, hash)?,
            context: self.verification_context.snapshot_for_transaction(tx),
        })
    }

    fn admission_plan(
        &self,
        tx: &Transaction,
        hash: UInt256,
    ) -> Result<AdmissionPlan, VerifyResult> {
        if self.contains_key(&hash) {
            return Err(VerifyResult::AlreadyInPool);
        }

        let (conflicts_to_remove, _) = self.check_conflicts(tx)?;

        if let Some(limit) = self.effective_sender_limit()
            && let Some(sender) = Self::effective_sender(tx)
        {
            let replaced_from_same_sender = conflicts_to_remove
                .iter()
                .filter(|item| Self::effective_sender(&item.transaction) == Some(sender))
                .count();
            if self.sender_transaction_count_reaches(
                &sender,
                replaced_from_same_sender.saturating_add(limit),
            ) {
                return Err(VerifyResult::PolicyFail);
            }
        }

        // Delay the capacity verdict until after inexpensive validation, but
        // before a custom witness enters the VM.
        let pool_full_and_unfit = self.count().saturating_sub(conflicts_to_remove.len())
            >= self.capacity
            && !self.can_transaction_fit_in_pool(tx);
        Ok(AdmissionPlan {
            conflicts: conflicts_to_remove,
            pool_full_and_unfit,
            ai_fee_floor_bps: self.ai_fee_floor_bps,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn try_add_inner(
        &mut self,
        tx: Transaction,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        preverified: bool,
        prefetched_presence: Option<neo_execution::TransactionPresence>,
        preclassified: Option<&[neo_execution::ledger::StandardWitnessVerification]>,
        firewall_checked: bool,
    ) -> (VerifyResult, bool) {
        let sender_verified =
            |list: Option<&[neo_execution::ledger::StandardWitnessVerification]>| {
                list.and_then(|items| items.first()).is_some_and(|kind| {
                    matches!(
                        kind,
                        neo_execution::ledger::StandardWitnessVerification::Signature
                            | neo_execution::ledger::StandardWitnessVerification::MultiSignature(_)
                    )
                })
            };
        let hash = match tx.try_hash() {
            Ok(hash) => hash,
            Err(error) => {
                tracing::warn!(
                    target: "neo::mempool",
                    error = %error,
                    "transaction hash computation failed, rejecting mempool insert"
                );
                return (VerifyResult::Invalid, false);
            }
        };

        if !firewall_checked
            && let Some(fw) = &self.tx_firewall
            && let Some(matched) =
                fw.check_transaction(&tx, neo_primitives::time_provider::unix_millis())
        {
            return (matched.admission_result(), sender_verified(preclassified));
        }

        if let Some(handler) = &self.new_transaction {
            let mut args = NewTransactionEventArgs {
                transaction: tx.clone(),
                snapshot: snapshot.clone(),
                cancel: false,
            };
            handler(self, &mut args);
            if args.cancel {
                return (VerifyResult::PolicyFail, sender_verified(preclassified));
            }
        }

        let plan = match self.admission_plan(&tx, hash) {
            Ok(plan) => plan,
            Err(result) => return (result, sender_verified(preclassified)),
        };

        let classified = if !preverified {
            match neo_execution::ledger::verify_transaction_state_independent_classified_inline(
                &tx, settings,
            ) {
                Ok(classified) => Some(classified),
                Err(state_independent_result) => return (state_independent_result, false),
            }
        } else {
            None
        };
        let effective_classified = preclassified.or_else(|| {
            classified
                .as_ref()
                .map(neo_execution::ledger::ClassifiedWitnesses::as_slice)
        });
        let sender_auth = sender_verified(effective_classified);

        // Reuse a view-scoped SnapshotValidationCache whenever `snapshot` is an
        // unmutated pinned snapshot at the same `(store_id, version)` and
        // validation settings, eliminating redundant height/policy/balance reads.
        let validation_cache = if let Some(view) = snapshot.immutable_backing_view() {
            let settings_key = snapshot_validation_settings_key(settings);
            let matches = self
                .cached_snapshot_validation
                .as_ref()
                .is_some_and(|(v, sk, _)| *v == view && *sk == settings_key);
            if !matches {
                self.cached_snapshot_validation =
                    neo_execution::ledger::SnapshotValidationCache::try_new(snapshot, settings)
                        .ok()
                        .map(|cache| (view, settings_key, cache));
            }
            self.cached_snapshot_validation
                .as_mut()
                .map(|(_, _, cache)| cache)
        } else {
            None
        };
        let (result, deadline) = plan.verify(
            &tx,
            settings,
            snapshot,
            &self.verification_context,
            effective_classified,
            prefetched_presence,
            validation_cache,
        );
        if result != VerifyResult::Succeed {
            if matches!(
                result,
                VerifyResult::LocalFailure | VerifyResult::UnableToVerify
            ) && let Some(firewall) = &self.tx_firewall
            {
                use neo_execution::ledger::validation::transaction_witness::outstanding_witness_check_at;
                let watch = deadline
                    .and_then(|until| outstanding_witness_check_at(&tx, snapshot, Some(until)))
                    .map(|worker| (Instant::now(), worker));
                if result == VerifyResult::LocalFailure {
                    firewall.observe_admission_timeout(
                        &tx,
                        neo_primitives::time_provider::unix_millis(),
                        watch,
                    );
                } else if let Some(watch) = watch {
                    // A worker which only got part of its budget may still be
                    // blocked. Watch it without counting a timeout or a retry.
                    firewall.watch_deferred_admission(
                        &tx,
                        neo_primitives::time_provider::unix_millis(),
                        watch,
                    );
                }
            }
            return (result, sender_auth);
        }
        if let Some(firewall) = &self.tx_firewall {
            firewall.forget_admission_timeout(&hash, &tx);
        }
        let conflicts_to_remove = plan.conflicts;
        let replaced_conflict_fee = (!conflicts_to_remove.is_empty()).then(|| {
            conflicts_to_remove
                .iter()
                .map(|i| i.transaction.network_fee())
                .fold(0i64, i64::saturating_add)
        });
        let admitted_sender = Self::effective_sender(&tx);
        let admitted_nf = tx.network_fee();
        let admitted_fpb = tx.fee_per_byte();
        let valid_until_block = tx.valid_until_block();

        let item = PoolItem::new_with_hash(tx, hash, true);
        let admitted_ms = item
            .timestamp
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map_or_else(neo_primitives::time_provider::unix_millis, |d| {
                d.as_millis() as u64
            });
        self.verification_context.add_transaction(&item.transaction);
        self.add_sender_count(&item.transaction);
        self.register_conflicts(hash, &item.transaction);
        let inserted = self.verified.insert(hash, item);
        debug_assert!(inserted);
        self.record_verified_witness_ticket_parts(hash, valid_until_block);
        // Only track fee-escalation strikes after witness & state-dependent verification succeed,
        // preventing unauthenticated peers from framing victim sender addresses.
        if let Some(sender) = admitted_sender {
            let _ = self.fee_escalation.record_verified_admission(
                sender,
                admitted_nf,
                admitted_fpb,
                replaced_conflict_fee,
                admitted_ms,
            );
        }

        if !conflicts_to_remove.is_empty() {
            let mut removed_conflicts = Vec::with_capacity(conflicts_to_remove.len());
            for removed_item in conflicts_to_remove {
                let removed_hash = removed_item.transaction.hash();
                if let Some(item) = self.try_remove_verified(removed_hash) {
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
                return (VerifyResult::OutOfMemory, true);
            }
        }

        if let Some(handler) = &self.transaction_added
            && let Some(stored) = self.verified.get(&hash)
        {
            handler(self, &stored.transaction);
        }

        (VerifyResult::Succeed, true)
    }
}

/// The candidate's pending fee, conflict and capacity information at one
/// instant. No pool lock or mutable pool state is held during verification.
#[derive(Debug)]
pub struct TransactionPreflight<'tx> {
    tx: &'tx Transaction,
    plan: AdmissionPlan,
    context: TransactionVerificationContext,
}

impl TransactionPreflight<'_> {
    /// Verify the candidate against the supplied ledger snapshot and the
    /// captured pool state without admitting, evicting, or relaying anything.
    #[must_use]
    pub fn verify(
        self,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
    ) -> VerifyResult {
        let classified =
            match neo_execution::ledger::verify_transaction_state_independent_classified_inline(
                self.tx, settings,
            ) {
                Ok(classified) => classified,
                Err(result) => return result,
            };
        let (result, _) = self.plan.verify(
            self.tx,
            settings,
            snapshot,
            &self.context,
            Some(classified.as_slice()),
            None,
            None,
        );
        result
    }
}

#[derive(Debug)]
struct AdmissionPlan {
    conflicts: Vec<PoolItem>,
    pool_full_and_unfit: bool,
    ai_fee_floor_bps: u32,
}

impl AdmissionPlan {
    fn verify(
        &self,
        tx: &Transaction,
        settings: &ProtocolSettings,
        snapshot: &PersistenceDataCache,
        context: &TransactionVerificationContext,
        classified_slice: Option<&[neo_execution::ledger::StandardWitnessVerification]>,
        prefetched_presence: Option<neo_execution::TransactionPresence>,
        cache: Option<&mut SnapshotValidationCache>,
    ) -> (VerifyResult, Option<Instant>) {
        // Leave expiry to ledger validation. Iara's SystemFee check must
        // precede it, even for a full pool. The optional local fee floor
        // applies only to candidates that have not expired.
        let current_height = if self.ai_fee_floor_bps > 10_000 {
            match cache.as_ref() {
                Some(cache) => Some(cache.height()),
                None => LedgerContract::new().current_index(snapshot).ok(),
            }
        } else {
            None
        };
        if current_height.is_some_and(|height| tx.valid_until_block() > height) {
            let base_fee = match cache.as_ref() {
                Some(c) => c.fee_per_byte(),
                None => PolicyContract::new()
                    .get_fee_per_byte_snapshot(snapshot)
                    .unwrap_or(PolicyContract::DEFAULT_FEE_PER_BYTE as i64),
            }
            .max(0) as u128;
            let required_fee = (base_fee * u128::from(self.ai_fee_floor_bps)).div_ceil(10_000);
            if (tx.fee_per_byte().max(0) as u128) < required_fee {
                return (VerifyResult::PolicyFail, None);
            }
        }

        let conflict_transactions: Vec<&Transaction> = self
            .conflicts
            .iter()
            .map(|item| item.transaction.as_ref())
            .collect();

        // Standard-witness ECDSA signatures were already verified (either by
        // `verify_transaction_state_independent_classified` above or by `TransactionRouter`).
        // Enforce a local wall-clock ceiling only when a non-standard witness may enter the VM.
        let needs_vm_deadline = classified_slice.is_none_or(|list| {
            list.iter().any(|kind| {
                matches!(
                    kind,
                    neo_execution::ledger::StandardWitnessVerification::NonStandard
                )
            })
        });
        let witness_deadline = needs_vm_deadline.then(|| {
            std::time::Instant::now() + neo_execution::ledger::DEFAULT_MEMPOOL_WITNESS_TIMEOUT
        });
        let custom_witness_gate = || {
            if self.pool_full_and_unfit {
                Err(VerifyResult::OutOfMemory)
            } else {
                Ok(())
            }
        };
        let result = if let Some(cache) = cache {
            cache.verify_state_dependent_classified_refs_with_gate_and_presence(
                tx,
                settings,
                snapshot,
                classified_slice,
                prefetched_presence,
                Some(context),
                &conflict_transactions,
                witness_deadline,
                Some(&custom_witness_gate),
            )
        } else {
            neo_execution::ledger::verify_transaction_state_dependent_classified_refs_with_gate(
                tx,
                settings,
                snapshot,
                current_height,
                classified_slice,
                prefetched_presence,
                Some(context),
                &conflict_transactions,
                witness_deadline,
                Some(&custom_witness_gate),
            )
        };
        if result != VerifyResult::Succeed {
            return (result, witness_deadline);
        }

        if self.pool_full_and_unfit {
            return (VerifyResult::OutOfMemory, None);
        }

        (VerifyResult::Succeed, None)
    }
}

#[cfg(test)]
mod tests;
