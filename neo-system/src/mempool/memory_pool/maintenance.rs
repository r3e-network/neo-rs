//! Block persistence updates, reverification, and capacity eviction for `MemoryPool`.

use super::*;
use crate::mempool::tx_firewall::{HoldDuration, OperatorHold};

impl MemoryPool {
    /// Removes transactions committed in the provided block, evicts conflicts,
    /// and re-verifies remaining transactions using the per-block time budget.
    pub fn update_pool_for_block_persisted(
        &mut self,
        block: &neo_protocol::payloads::block::Block,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        header_backlog_present: bool,
    ) {
        self.update_pool_after_persist(
            std::slice::from_ref(block),
            Some(snapshot),
            settings,
            header_backlog_present,
        );
    }

    /// Removes transactions committed across a contiguous persisted batch, evicts
    /// conflicts in one pass, invalidates verified entries once, and triggers at
    /// most one reverification pass at the end of the batch.
    pub fn update_pool_for_block_batch_persisted(
        &mut self,
        blocks: &[Arc<neo_protocol::payloads::block::Block>],
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        header_backlog_present: bool,
    ) {
        self.update_pool_after_persist(blocks, Some(snapshot), settings, header_backlog_present);
    }

    /// Always apply canonical removals and invalidate tickets. A missing reader
    /// defers only revalidation until the next timer tick. Return whether to
    /// schedule another immediate idle pass.
    pub(crate) fn update_pool_after_persist(
        &mut self,
        blocks: &[impl std::borrow::Borrow<neo_protocol::payloads::block::Block>],
        snapshot: Option<&PersistenceDataCache>,
        settings: &ProtocolSettings,
        header_backlog_present: bool,
    ) -> bool {
        let Some(last) = blocks.last() else {
            return false;
        };
        if self.verified.is_empty() && self.unverified.is_empty() {
            if !self.conflicts.is_empty() {
                self.conflicts.clear();
            }
            return false;
        }

        let mut conflicting_items = Vec::new();
        let mut conflicts: hashbrown::HashMap<UInt256, hashbrown::HashSet<UInt160>> =
            hashbrown::HashMap::new();
        let mut persisted: hashbrown::HashSet<UInt256> = hashbrown::HashSet::new();

        for block in blocks {
            for tx in &block.borrow().transactions {
                let tx_hash = tx.hash();
                persisted.insert(tx_hash);
                if self.try_remove_verified(tx_hash).is_none() {
                    let _ = self.try_remove_unverified(tx_hash);
                }

                if tx.signers().is_empty() {
                    continue;
                }
                for attr in tx.attributes() {
                    if let TransactionAttribute::Conflicts(Conflicts { hash }) = attr {
                        let entry = conflicts.entry(*hash).or_default();
                        entry.extend(tx.signers().iter().map(|signer| signer.account));
                    }
                }
            }
        }

        if !conflicts.is_empty() || !persisted.is_empty() {
            // Direct indexed lookup for verified + unverified conflicting txs:
            // (1) pool txs whose hash appears in `conflicts` with a common signer, and
            // (2) pool txs declaring `Conflicts { hash }` against a `persisted` tx.
            let mut stale = hashbrown::HashSet::new();
            for (target_hash, block_signers) in &conflicts {
                let item = self
                    .verified
                    .get(target_hash)
                    .or_else(|| self.unverified.get(target_hash));
                if let Some(item) = item
                    && item
                        .transaction
                        .signers()
                        .iter()
                        .any(|signer| block_signers.contains(&signer.account))
                {
                    stale.insert(*target_hash);
                }
            }
            for persisted_hash in &persisted {
                if let Some(tx_hashes) = self.conflicts.get(persisted_hash) {
                    stale.extend(tx_hashes.iter().copied());
                }
                if let Some(tx_hashes) = self.unverified_conflicts.get(persisted_hash) {
                    stale.extend(tx_hashes.iter().copied());
                }
            }

            for hash in stale {
                if let Some(removed) = self
                    .try_remove_verified(hash)
                    .or_else(|| self.try_remove_unverified(hash))
                {
                    conflicting_items.push(Arc::unwrap_or_clone(removed.transaction));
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

        if last.borrow().index() > 0 && header_backlog_present {
            return false;
        }
        let Some(snapshot) = snapshot else {
            return false;
        };

        let time_budget = reverify_time_budget(self._max_milliseconds_to_reverify_tx);

        self.reverify_unverified_transactions(
            settings.max_transactions_per_block as usize,
            snapshot,
            settings,
            time_budget,
        )
    }

    /// Invalidates all verified transactions by moving them back into the
    /// unverified set and resetting the verification context, matching C#
    /// `MemoryPool.InvalidateAllTransactions`, and clears quarantine state when
    /// `feature = "quarantine"` is enabled.
    pub fn invalidate_all_transactions(&mut self) {
        self.invalidate_verified_transactions();
        #[cfg(feature = "quarantine")]
        self.clear_quarantine_state();
    }

    #[cfg(feature = "quarantine")]
    fn remove_quarantine_state(&mut self, hash: &UInt256) {
        if self.quarantine.remove(hash).is_some() {
            self.quarantine_revision = self.quarantine_revision.wrapping_add(1);
        }
        self.quarantine_history.remove(hash);
    }

    #[cfg(feature = "quarantine")]
    pub(super) fn clear_quarantine_state(&mut self) {
        if !self.quarantine.is_empty() {
            self.quarantine_revision = self.quarantine_revision.wrapping_add(1);
        }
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
        let Ok(hash) = tx.try_hash() else {
            return false;
        };
        if self.contains_key(&hash) {
            return false;
        }
        let item = PoolItem::new_with_hash(tx, hash, false);
        self.add_sender_count(&item.transaction);
        self.register_unverified_conflicts(hash, &item.transaction);
        self.unverified.insert(hash, item);
        true
    }

    /// Re-verifies a limited number of unverified transactions, promoting valid ones back into the
    /// verified set. Returns `true` when the actor should continue immediately.
    /// If progress is blocked the next maintenance tick retries the pending set.
    pub fn reverify_top_unverified_transactions(
        &mut self,
        max_to_verify: usize,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        header_backlog_present: bool,
    ) -> bool {
        // C# `MemoryPool.ReVerifyTopUnverifiedTransactionsIfNeeded`: pause
        // reverification completely and return `false` while headers lag behind.
        if header_backlog_present {
            return false;
        }

        if max_to_verify > 0 && !self.unverified.is_empty() {
            // Throttle reverification to 1 transaction when verified pool already
            // holds more than a full block's worth of transactions.
            let verify_count =
                if self.verified.sorted_len() > settings.max_transactions_per_block as usize {
                    1
                } else {
                    max_to_verify
                };
            let time_budget = reverify_time_budget(self._max_milliseconds_to_reverify_tx_per_idle);
            return self.reverify_unverified_transactions(
                verify_count,
                snapshot,
                settings,
                time_budget,
            );
        }

        !self.unverified.is_empty()
    }

    pub(super) fn reverify_unverified_transactions(
        &mut self,
        max_to_verify: usize,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        time_budget: Option<Duration>,
    ) -> bool {
        self.reverify_with_witness_budget(
            max_to_verify,
            snapshot,
            settings,
            time_budget,
            neo_execution::ledger::DEFAULT_MEMPOOL_WITNESS_TIMEOUT,
            None,
        )
    }

    pub(super) fn reverify_with_witness_budget(
        &mut self,
        max_to_verify: usize,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        time_budget: Option<Duration>,
        witness_budget: Duration,
        before_custom_witness: Option<&dyn Fn() -> Result<(), VerifyResult>>,
    ) -> bool {
        if max_to_verify == 0 || self.unverified.is_empty() {
            return !self.unverified.is_empty();
        }

        let pending_before = self.unverified.len();
        let verify_count = max_to_verify.min(self.unverified.sorted_len());
        if verify_count == 0 {
            return !self.unverified.is_empty();
        }

        let start_instant = Instant::now();

        // Look past a small number of busy checks even when the pool's
        // throttle permits just one verdict. Keep inspection bounded under
        // sustained pressure and leave the normal verification limit intact.
        const BUSY_LOOKAHEAD: usize = 4;
        let candidates: Vec<PoolItem> = self
            .unverified
            .by_priority_descending()
            .take(verify_count.saturating_add(BUSY_LOOKAHEAD))
            .cloned()
            .collect();

        // When restoring unverified pools without prior ECDSA verification,
        // check state-independent validity in parallel so witness crypto does not
        // serialize the maintenance loop.
        let parallel_si = if time_budget.is_none_or(|budget| budget >= Duration::from_millis(10))
            && candidates
                .iter()
                .take(verify_count)
                .filter(|item| !item.state_independent_verified)
                .count()
                >= 4
        {
            candidates
                .par_iter()
                .take(verify_count)
                .map(|item| {
                    if item.state_independent_verified {
                        None
                    } else {
                        Some(verify_transaction_state_independent(
                            &item.transaction,
                            settings,
                        ))
                    }
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };

        let cache_key = snapshot
            .immutable_backing_view()
            .map(|view| (view, super::snapshot_validation_settings_key(settings)));
        let mut validation_cache = match cache_key {
            Some((view, settings_key)) => {
                if self
                    .cached_snapshot_validation
                    .as_ref()
                    .is_some_and(|(v, sk, _)| *v == view && *sk == settings_key)
                {
                    self.cached_snapshot_validation
                        .take()
                        .expect("verified Some")
                        .2
                } else {
                    let Ok(cache) = SnapshotValidationCache::try_new(snapshot, settings) else {
                        return false;
                    };
                    cache
                }
            }
            None => {
                let Ok(cache) = SnapshotValidationCache::try_new(snapshot, settings) else {
                    // Corrupt ledger tip / policy integers: cannot reverify safely.
                    // Leave candidates in unverified until the store is healthy.
                    return false;
                };
                cache
            }
        };
        let required_fee_per_byte = if self.ai_fee_floor_bps > 10_000 {
            let base_fee = validation_cache.fee_per_byte().max(0) as u128;
            Some((base_fee * u128::from(self.ai_fee_floor_bps)).div_ceil(10_000))
        } else {
            None
        };
        let mut reverified_hashes = Vec::with_capacity(candidates.len());
        let mut invalidated = Vec::new();
        let mut capacity_evicted = Vec::new();

        let mut busy = 0;
        for (idx, mut item) in candidates.into_iter().enumerate() {
            if idx - busy >= verify_count {
                break;
            }
            if let Some(budget) = time_budget
                && start_instant.elapsed() > budget
            {
                break;
            }

            let hash = item.priority.hash;
            if !self.unverified.contains_key(&hash) {
                continue;
            }

            if let Some(required_fee) = required_fee_per_byte
                && (item.transaction.fee_per_byte().max(0) as u128) < required_fee
            {
                let _ = self.try_remove_unverified(hash);
                invalidated.push(Arc::unwrap_or_clone(item.transaction));
                continue;
            }

            if let Some(fw) = &self.tx_firewall
                && let Some(matched) = fw.check_transaction(
                    &item.transaction,
                    neo_primitives::time_provider::unix_millis(),
                )
            {
                let _ = self.try_remove_unverified(hash);
                let dest = if matched.admission_result() == VerifyResult::UnableToVerify {
                    &mut capacity_evicted
                } else {
                    &mut invalidated
                };
                dest.push(Arc::unwrap_or_clone(item.transaction));
                continue;
            }

            if !item.state_independent_verified {
                let si_result = parallel_si
                    .get(idx)
                    .and_then(|res| *res)
                    .unwrap_or_else(|| {
                        verify_transaction_state_independent(&item.transaction, settings)
                    });
                if si_result != VerifyResult::Succeed {
                    let _ = self.try_remove_unverified(hash);
                    invalidated.push(Arc::unwrap_or_clone(item.transaction));
                    continue;
                }
                item.state_independent_verified = true;
                if let Some(stored) = self.unverified.get_mut(&hash) {
                    stored.state_independent_verified = true;
                }
            }

            let Ok((conflicts, _)) = self.check_conflicts(&item.transaction) else {
                let _ = self.try_remove_unverified(hash);
                invalidated.push(Arc::unwrap_or_clone(item.transaction));
                continue;
            };

            // Do not clamp the per-transaction VM witness deadline to the remaining
            // batch `time_budget`: `start_instant.elapsed() > budget` is already
            // enforced between transactions at the top of the loop, whereas a
            // truncated witness deadline would falsely evict valid custom-witness
            // transactions as `NoLongerValid`.
            let per_tx_deadline = std::time::Instant::now() + witness_budget;
            let witness_deadline = Some(per_tx_deadline);
            let conflict_txs: Vec<&Transaction> = conflicts
                .iter()
                .map(|pool_item| pool_item.transaction.as_ref())
                .collect();
            let verify_result = validation_cache
                .verify_state_dependent_classified_refs_with_gate_and_presence(
                    &item.transaction,
                    settings,
                    snapshot,
                    None,
                    None,
                    Some(&self.verification_context),
                    &conflict_txs,
                    witness_deadline,
                    before_custom_witness,
                );

            if verify_result == VerifyResult::UnableToVerify {
                // No witness verdict. Preserve the entry and conflict indexes
                // without emitting a removal event, ticket or timeout strike.
                busy += 1;
                continue;
            }
            if verify_result == VerifyResult::Succeed {
                self.unverified.remove(&hash);
                self.unregister_unverified_conflicts(&hash, &item.transaction);
                self.register_conflicts(hash, &item.transaction);
                self.verification_context.add_transaction(&item.transaction);
                self.record_verified_witness_ticket(&item.transaction);
                self.verified.insert(hash, item);

                for conflict in conflicts {
                    let conflict_hash = conflict.priority.hash;
                    if let Some(removed) = self.try_remove_verified(conflict_hash) {
                        invalidated.push(Arc::unwrap_or_clone(removed.transaction));
                    }
                }

                reverified_hashes.push(hash);
            } else {
                let _ = self.try_remove_unverified(hash);
                // A host deadline makes no judgement on the witness. Free the
                // slot so the idle loop cannot keep retrying the same work.
                if verify_result == VerifyResult::LocalFailure {
                    if let Some(firewall) = &self.tx_firewall {
                        firewall.record_witness_timeout(
                            &item.transaction,
                            crate::mempool::tx_firewall::WitnessPhase::Reverification,
                            neo_primitives::time_provider::unix_millis(),
                        );
                    }
                    capacity_evicted.push(Arc::unwrap_or_clone(item.transaction));
                } else {
                    invalidated.push(Arc::unwrap_or_clone(item.transaction));
                }
            }
        }

        if let Some((view, settings_key)) = cache_key {
            self.cached_snapshot_validation = Some((view, settings_key, validation_cache));
        }

        if !reverified_hashes.is_empty() {
            let now = SystemTime::now();
            let mut blocks_till_rebroadcast = BLOCKS_TILL_REBROADCAST.max(1);
            if self.count() as i32 > self.rebroadcast_multiplier_threshold() {
                let scaled = (BLOCKS_TILL_REBROADCAST as i64)
                    .saturating_mul(self.count() as i64)
                    .saturating_div(self.rebroadcast_multiplier_threshold() as i64);
                blocks_till_rebroadcast = scaled.clamp(1, i32::MAX as i64) as i32;
            }

            if let Some(time_per_block) = resolve_time_per_block(snapshot, settings) {
                let rebroadcast_duration = time_per_block
                    .checked_mul(blocks_till_rebroadcast as u32)
                    .unwrap_or_else(|| Duration::from_secs(0));
                let rebroadcast_cutoff = now
                    .checked_sub(rebroadcast_duration)
                    .unwrap_or(SystemTime::UNIX_EPOCH);

                for hash in &reverified_hashes {
                    if let Some(stored) = self.verified.get_mut(hash)
                        && stored.last_broadcast_timestamp < rebroadcast_cutoff
                    {
                        if let Some(relay) = &self.transaction_relay {
                            relay(&stored.transaction);
                        }
                        stored.last_broadcast_timestamp = now;
                    }
                }
            }
        }

        self.emit_removed(capacity_evicted, TransactionRemovalReason::CapacityExceeded);
        self.emit_removed(invalidated, TransactionRemovalReason::NoLongerValid);

        !self.unverified.is_empty() && self.unverified.len() < pending_before
    }

    pub(super) fn try_remove_verified(&mut self, hash: UInt256) -> Option<PoolItem> {
        let item = self.detach_verified(hash)?;
        #[cfg(feature = "quarantine")]
        self.remove_quarantine_state(&hash);
        Some(item)
    }

    fn detach_verified(&mut self, hash: UInt256) -> Option<PoolItem> {
        let item = self.verified.remove(&hash)?;
        self.witness_tickets.remove(&hash);
        self.sub_sender_count(&item.transaction);
        self.verification_context
            .remove_transaction(&item.transaction);
        self.unregister_conflicts(&hash, &item.transaction);
        Some(item)
    }

    /// Removes `hash` from the verified set if present, returning `true` when removed.
    pub fn try_remove_verified_tx(&mut self, hash: &UInt256) -> bool {
        self.try_remove_verified(*hash).is_some()
    }

    /// Removes `hash` from the unverified set if present, returning `true` when removed.
    pub fn try_remove_unverified_tx(&mut self, hash: &UInt256) -> bool {
        self.try_remove_unverified(*hash).is_some()
    }

    fn emit_removed(&self, transactions: Vec<Transaction>, reason: TransactionRemovalReason) {
        if !transactions.is_empty()
            && let Some(handler) = &self.transaction_removed
        {
            handler(
                self,
                &TransactionRemovedEventArgs {
                    transactions,
                    reason,
                },
            );
        }
    }

    /// Place an exact-hash hold and remove the transaction under one pool lock.
    /// A full review queue or missing transaction leaves the pool untouched.
    pub fn hold_transaction(
        &mut self,
        hash: &UInt256,
        note: &str,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<OperatorHold, &'static str> {
        self.hold_transaction_inner(hash, note, HoldDuration::Timed(ttl_ms), now_ms)
    }

    /// Hold a pooled transaction until confirmation or its own ValidUntilBlock.
    /// Pass the canonical local height while holding the pool lock. No height
    /// supplied by the operator is used to set the deadline.
    pub fn hold_transaction_until_expiry(
        &mut self,
        hash: &UInt256,
        note: &str,
        current_height: u32,
        now_ms: u64,
    ) -> Result<OperatorHold, &'static str> {
        self.hold_transaction_inner(
            hash,
            note,
            HoldDuration::UntilExpiry { current_height },
            now_ms,
        )
    }

    fn hold_transaction_inner(
        &mut self,
        hash: &UInt256,
        note: &str,
        duration: HoldDuration,
        now_ms: u64,
    ) -> Result<OperatorHold, &'static str> {
        let (transaction, verified) = self
            .try_get_with_verified(hash)
            .ok_or("transaction has left the memory pool")?;
        let firewall = Arc::clone(self.tx_firewall.as_ref().ok_or("no firewall configured")?);
        let hold = firewall.install_hold(transaction, verified, note, duration, now_ms)?;
        let removed = if verified {
            self.detach_verified(*hash)
        } else {
            self.detach_unverified(*hash)
        };
        let Some(item) = removed else {
            firewall.take_hold(hash, hold.id, now_ms);
            return Err("transaction has left the memory pool");
        };
        // Keep any live automatic quarantine at its original deadline. An
        // early manual release must not restore local proposal eligibility.
        #[cfg(feature = "quarantine")]
        if !self.is_quarantined(hash, now_ms) {
            self.remove_quarantine_state(hash);
        }
        self.emit_removed(
            vec![Arc::unwrap_or_clone(item.transaction)],
            TransactionRemovalReason::NoLongerValid,
        );
        Ok(hold)
    }

    /// Actively evicts a transaction by hash from either `verified` or `unverified`
    /// and notifies `transaction_removed` listeners.
    pub fn evict_transaction(&mut self, hash: &UInt256, reason: TransactionRemovalReason) -> bool {
        let removed = self
            .try_remove_verified(*hash)
            .or_else(|| self.try_remove_unverified(*hash));
        if let Some(item) = removed {
            self.emit_removed(vec![Arc::unwrap_or_clone(item.transaction)], reason);
            true
        } else {
            false
        }
    }

    fn evict_matching<F>(&mut self, reason: TransactionRemovalReason, mut predicate: F) -> usize
    where
        F: FnMut(&Transaction) -> bool,
    {
        let mut hashes = Vec::new();
        for item in self.verified.values() {
            if predicate(&item.transaction) {
                hashes.push((item.priority.hash, true));
            }
        }
        for item in self.unverified.values() {
            if predicate(&item.transaction) {
                hashes.push((item.priority.hash, false));
            }
        }
        if hashes.is_empty() {
            return 0;
        }
        let mut removed = Vec::with_capacity(hashes.len());
        for (hash, from_verified) in hashes {
            let item = if from_verified {
                self.try_remove_verified(hash)
            } else {
                self.try_remove_unverified(hash)
            };
            if let Some(item) = item {
                removed.push(Arc::unwrap_or_clone(item.transaction));
            }
        }
        let count = removed.len();
        self.emit_removed(removed, reason);
        count
    }

    /// Actively evicts all pooled transactions attributed to `sender` (Notary-aware).
    pub fn evict_by_sender(&mut self, sender: &UInt160, reason: TransactionRemovalReason) -> usize {
        self.evict_matching(reason, |tx| Self::effective_sender(tx) == Some(*sender))
    }

    /// Actively evicts all pooled transactions whose script matches `script_hash` (SHA-256).
    pub fn evict_by_script_hash(
        &mut self,
        script_hash: &[u8; 32],
        reason: TransactionRemovalReason,
    ) -> usize {
        self.evict_matching(reason, |tx| {
            crate::mempool::tx_firewall::script_sha256(tx.script()) == *script_hash
        })
    }

    /// Actively evicts all pooled transactions statically referencing `contract`.
    pub fn evict_by_target_contract(
        &mut self,
        contract: &UInt160,
        reason: TransactionRemovalReason,
    ) -> usize {
        self.evict_matching(reason, |tx| {
            crate::mempool::tx_firewall::extract_called_contracts(tx.script()).contains(contract)
        })
    }

    /// Purges all pooled transactions whose `fee_per_byte()` is strictly below `min_fee_per_byte`.
    pub fn purge_below_fee_per_byte(&mut self, min_fee_per_byte: i64) -> usize {
        self.evict_matching(TransactionRemovalReason::CapacityExceeded, |tx| {
            tx.fee_per_byte() < min_fee_per_byte
        })
    }

    /// Evicts up to `max_evict` lowest-priority transactions (unverified first, then verified).
    pub fn evict_lowest_fee_batch(&mut self, max_evict: usize) -> usize {
        if max_evict == 0 {
            return 0;
        }
        let mut removed = Vec::with_capacity(max_evict.min(self.count()));
        while removed.len() < max_evict {
            let Some(hash) = self.unverified.lowest().map(|item| item.priority.hash) else {
                break;
            };
            if let Some(item) = self.try_remove_unverified(hash) {
                removed.push(Arc::unwrap_or_clone(item.transaction));
            }
        }
        while removed.len() < max_evict {
            let Some(hash) = self.verified.lowest().map(|item| item.priority.hash) else {
                break;
            };
            if let Some(item) = self.try_remove_verified(hash) {
                removed.push(Arc::unwrap_or_clone(item.transaction));
            }
        }
        let count = removed.len();
        self.emit_removed(removed, TransactionRemovalReason::CapacityExceeded);
        count
    }

    fn try_remove_unverified(&mut self, hash: UInt256) -> Option<PoolItem> {
        let item = self.detach_unverified(hash)?;
        #[cfg(feature = "quarantine")]
        self.remove_quarantine_state(&hash);
        Some(item)
    }

    fn detach_unverified(&mut self, hash: UInt256) -> Option<PoolItem> {
        let item = self.unverified.remove(&hash)?;
        self.sub_sender_count(&item.transaction);
        self.unregister_unverified_conflicts(&hash, &item.transaction);
        Some(item)
    }

    pub(crate) fn invalidate_verified_transactions(&mut self) {
        let prev_verified_revision = self.verified.revision();
        if self.unverified.is_empty() {
            std::mem::swap(&mut self.verified, &mut self.unverified);
            std::mem::swap(&mut self.conflicts, &mut self.unverified_conflicts);
        } else {
            // Merge the smaller set into the larger set in O(min(|V|, |U|) log N).
            if self.verified.len() > self.unverified.len() {
                std::mem::swap(&mut self.verified, &mut self.unverified);
                std::mem::swap(&mut self.conflicts, &mut self.unverified_conflicts);
            }
            for item in self.verified.drain_by_priority() {
                let hash = item.priority.hash;
                self.register_unverified_conflicts(hash, &item.transaction);
                self.unverified.insert(hash, item);
            }
            self.conflicts.clear();
        }
        // Preserve strict monotonicity across swaps so candidate block
        // templates at the same height never collide with a prior revision.
        self.verified.bump_revision_past(prev_verified_revision);

        self.verification_context = TransactionVerificationContext::new();
        self.cached_snapshot_validation = None;
        let next_epoch = self.witness_tickets.current_epoch().saturating_add(1);
        self.witness_tickets.advance_epoch(next_epoch);
    }

    pub(super) fn remove_over_capacity(&mut self) -> Vec<Transaction> {
        let mut removed = Vec::with_capacity(self.count().saturating_sub(self.capacity));

        while self.count() > self.capacity {
            let candidate_verified = self
                .verified
                .lowest()
                .map(|item| (item.priority.hash, item.priority));
            let candidate_unverified = self
                .unverified
                .lowest()
                .map(|item| (item.priority.hash, item.priority));

            let (hash, from_verified) = match (candidate_verified, candidate_unverified) {
                (Some((vh, vp)), Some((uh, up))) => {
                    if vp <= up {
                        (vh, true)
                    } else {
                        (uh, false)
                    }
                }
                (Some((vh, _)), None) => (vh, true),
                (None, Some((uh, _))) => (uh, false),
                (None, None) => break,
            };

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
