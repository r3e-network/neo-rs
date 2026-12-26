use super::*;
use crate::blockchain::OverlayAdmissionPort;
use neo_execution::ledger::PersistenceAdmission;
use neo_execution::ledger::blockchain::RetainedBlock;
use rayon::prelude::*;

/// Maximum contiguous blocks coalesced into one write-back transaction during sync.
const MAX_SYNC_WRITE_BACK_BLOCKS: usize = 512;

/// Transaction ceiling per coalesced write-back batch to keep overlay memory bounded.
const MAX_SYNC_WRITE_BACK_TXS: usize = 4096;

/// Lag (in blocks behind `header_height`) above which pruned `PathTrie` nodes defer
/// per-block MPT updates during catch-up sync and rebuild bottom-up near tip.
const CATCHUP_DEFER_MPT_LAG_BLOCKS: u32 = 1024;

/// Lag threshold (in blocks behind `header_height`) at which deferred catch-up MPT
/// rebuilds bottom-up from live plain state and resumes per-block updates.
const CATCHUP_REBUILD_MPT_WITHIN_BLOCKS: u32 = 256;

impl Blockchain {
    pub(in crate::blockchain) async fn handle_persist_completed(&self, persist: PersistCompleted) {
        let started = std::time::Instant::now();
        self.complete_persist(persist).await;
        self.pipeline_perf.completed(started.elapsed());
    }

    pub(in crate::blockchain) fn prune_unverified_senders_up_to(&self, index: u32) {
        let mut senders = self.unverified_senders.lock();
        if index == u32::MAX {
            senders.clear();
        } else {
            let kept = senders.split_off(&(index + 1));
            *senders = kept;
        }
    }

    pub(super) fn find_tip_in_store(
        ledger_contract: &LedgerContract,
        store_cache: &StoreCache,
    ) -> Option<(u32, UInt256)> {
        ledger_contract
            .get_block_hash_by_index(store_cache, 1)
            .ok()
            .flatten()?;

        let mut low = 1u32;
        let mut high = 1u32;

        loop {
            let next = high.saturating_mul(2);
            if next == high {
                break;
            }

            if ledger_contract
                .get_block_hash_by_index(store_cache, next)
                .ok()
                .flatten()
                .is_some()
            {
                low = next;
                high = next;
            } else {
                high = next;
                break;
            }
        }

        if high == low {
            let hash = ledger_contract
                .get_block_hash_by_index(store_cache, low)
                .ok()
                .flatten()?;
            return Some((low, hash));
        }

        let mut left = low;
        let mut right = high.saturating_sub(1);
        while left < right {
            let mid = left + (right - left).div_ceil(2);
            if ledger_contract
                .get_block_hash_by_index(store_cache, mid)
                .ok()
                .flatten()
                .is_some()
            {
                left = mid;
            } else {
                right = mid.saturating_sub(1);
            }
        }

        let hash = ledger_contract
            .get_block_hash_by_index(store_cache, left)
            .ok()
            .flatten()?;
        Some((left, hash))
    }

    async fn complete_persist(&self, persist: PersistCompleted) {
        let PersistCompleted { block } = persist;
        let Some((index, hash)) = Self::block_hash_with_warn(
            block.as_ref(),
            "persist completed block hash computation failed",
        ) else {
            return;
        };
        let tx_count = block.transactions.len();
        tracing::debug!(
            target: "neo",
            %hash,
            index,
            tx_count,
            "persist completed for block"
        );

        {
            let prev_hash = *block.prev_hash();
            if !prev_hash.is_zero() {
                self.cache.remove_verified(&prev_hash);
            }

            // The entry of the new tip keeps the charge the block was cached
            // with. A block that was persisted without having been cached is
            // only retained when the budget has room for it as things stand.
            if !self.cache.contains_verified(&hash)
                && let Some(retained) = self.cache.try_retain(Arc::clone(&block), hash)
            {
                self.cache.insert_verified(retained);
            }
        }

        // `NeoSystem::persist_block` advances the shared ledger only after the
        // store commit succeeds. This completion handler owns post-commit pool
        // maintenance and notifications, not a second ledger insertion.

        for transaction in &block.transactions {
            let tx_hash = match transaction.try_hash() {
                Ok(hash) => hash,
                Err(error) => {
                    tracing::warn!(
                        target: "neo",
                        error = %error,
                        "transaction hash computation failed while clearing ledger cache after persist"
                    );
                    continue;
                }
            };
            self.ledger.remove_transaction(&tx_hash);
        }

        if let Some(context) = &self.system_context {
            // Remove persisted headers BEFORE checking `has_header_backlog` so a
            // live tip block does not falsely look like a header backlog and strand
            // surviving mempool transactions in `unverified`.
            context.header_cache().remove_up_to(index);
            let pool_non_empty = context.memory_pool().lock().count() > 0;
            if pool_non_empty {
                let store_cache = context.store_cache();
                let snapshot = store_cache.data_cache();
                let settings = context.settings();
                let header_backlog_present = self.has_header_backlog(context);
                let has_unverified = {
                    let mempool = context.memory_pool();
                    let mut pool = mempool.lock();
                    pool.update_pool_for_block_persisted(
                        block.as_ref(),
                        snapshot,
                        settings.as_ref(),
                        header_backlog_present,
                    );
                    pool.unverified_count() > 0
                };
                if !header_backlog_present && has_unverified {
                    let _ = context.blockchain.try_send(BlockchainCommand::Idle);
                }
            }
            context.forget_rejections();
            if !block.transactions.is_empty() && context.tx_firewall().active_count() > 0 {
                let committed_hashes: Vec<_> = block
                    .transactions
                    .iter()
                    .map(neo_protocol::payloads::Transaction::hash)
                    .collect();
                context
                    .tx_firewall()
                    .prune_committed_hashes(committed_hashes.iter());
            }

            // Single-block transitions across `CATCHUP_REBUILD_MPT_WITHIN_BLOCKS`
            // (including emptying the header cache at tip) also trigger bottom-up
            // PathTrie rebuild so deferred mode always exits near tip.
            let header_height = context
                .header_cache()
                .last()
                .map_or(index, |header| header.index());
            self.maybe_rebuild_deferred_mpt(context, index, header_height)
                .await;

            // TaskManager depends on persist notifications to release per-peer
            // block queues and request subsequent ranges.
            context
                .event_bus()
                .publish_persist_completed(PersistCompleted {
                    block: Arc::clone(&block),
                });
        }

        self.cache.remove_unverified_index(index);
        self.prune_unverified_senders_up_to(index);

        self._extensible_witness_white_list.write().await.clear();
    }

    pub(in crate::blockchain) async fn handle_persist_completed_batch(
        &self,
        blocks: &[Arc<Block>],
    ) {
        if blocks.is_empty() {
            return;
        }
        let started = std::time::Instant::now();
        let Some(first) = blocks.first() else {
            return;
        };
        let prev_tip_hash = *first.prev_hash();
        if !prev_tip_hash.is_zero() {
            self.cache.remove_verified(&prev_tip_hash);
        }

        let mut last_index = 0u32;
        for block in blocks {
            let Some((index, _hash)) = Self::block_hash_with_warn(
                block.as_ref(),
                "persist completed batch block hash computation failed",
            ) else {
                continue;
            };
            last_index = index;
            for transaction in &block.transactions {
                if let Ok(tx_hash) = transaction.try_hash() {
                    self.ledger.remove_transaction(&tx_hash);
                }
            }
            self.cache.remove_unverified_index(index);
            self.prune_unverified_senders_up_to(index);
        }

        self.cache.remove_unverified_index(last_index);
        self.prune_unverified_senders_up_to(last_index);

        if let Some(last) = blocks.last()
            && let Some((_, last_hash)) = Self::block_hash_with_warn(
                last.as_ref(),
                "persist completed batch tip hash computation failed",
            )
            && !self.cache.contains_verified(&last_hash)
            && let Some(retained) = self.cache.try_retain(Arc::clone(last), last_hash)
        {
            self.cache.insert_verified(retained);
        }

        if let Some(context) = &self.system_context {
            // Remove persisted headers before querying `has_header_backlog` so the
            // final block of a synced batch triggers mempool reverification.
            context.header_cache().remove_up_to(last_index);
            let pool_non_empty = context.memory_pool().lock().count() > 0;
            if pool_non_empty {
                let store_cache = context.store_cache();
                let snapshot = store_cache.data_cache();
                let settings = context.settings();
                let header_backlog_present = self.has_header_backlog(context);
                let has_unverified = {
                    let mempool = context.memory_pool();
                    let mut pool = mempool.lock();
                    pool.update_pool_for_block_batch_persisted(
                        blocks,
                        snapshot,
                        settings.as_ref(),
                        header_backlog_present,
                    );
                    pool.unverified_count() > 0
                };
                if !header_backlog_present && has_unverified {
                    let _ = context.blockchain.try_send(BlockchainCommand::Idle);
                }
            }
            context.forget_rejections();
            if context.tx_firewall().active_count() > 0 {
                let committed_hashes: Vec<_> = blocks
                    .iter()
                    .flat_map(|b| {
                        b.transactions
                            .iter()
                            .map(neo_protocol::payloads::Transaction::hash)
                    })
                    .collect();
                if !committed_hashes.is_empty() {
                    context
                        .tx_firewall()
                        .prune_committed_hashes(committed_hashes.iter());
                }
            }
            let bus = context.event_bus();
            for block in blocks {
                bus.publish_persist_completed(PersistCompleted {
                    block: Arc::clone(block),
                });
            }
        }

        self._extensible_witness_white_list.write().await.clear();
        self.pipeline_perf.completed(started.elapsed());
    }

    pub(in crate::blockchain) async fn try_persist_cached_batch(
        &self,
        start_index: u32,
        max_blocks: usize,
        context: &Arc<NeoSystemContext>,
        header_height: u32,
        allow_verified_cache: bool,
    ) -> Option<Vec<Arc<Block>>> {
        self.try_persist_cached_batch_inner(
            None,
            start_index,
            max_blocks,
            context,
            header_height,
            allow_verified_cache,
        )
        .await
    }

    pub(in crate::blockchain) async fn try_persist_cached_batch_with_head(
        &self,
        head: Arc<Block>,
        max_blocks: usize,
        context: &Arc<NeoSystemContext>,
        header_height: u32,
    ) -> Option<Vec<Arc<Block>>> {
        let start_index = head.index();
        self.try_persist_cached_batch_inner(
            Some(head),
            start_index,
            max_blocks,
            context,
            header_height,
            false,
        )
        .await
    }

    async fn try_persist_cached_batch_inner(
        &self,
        head: Option<Arc<Block>>,
        start_index: u32,
        max_blocks: usize,
        context: &Arc<NeoSystemContext>,
        header_height: u32,
        allow_verified_cache: bool,
    ) -> Option<Vec<Arc<Block>>> {
        // Non-empty mempool no longer disables coalesced sync write-back:
        // `handle_persist_completed_batch` evicts committed/conflicting txs
        // in one pass and triggers at most one trailing reverify.
        if max_blocks < 2 || start_index >= header_height {
            return None;
        }
        let next_idx = start_index.saturating_add(1);
        let has_head = head.is_some();
        if (!has_head && !self.cache.contains_unverified_height(start_index))
            || (!allow_verified_cache && !self.cache.contains_unverified_height(next_idx))
        {
            return None;
        }
        let system = context.neo_system()?;

        let limit = max_blocks.min(MAX_SYNC_WRITE_BACK_BLOCKS);
        let mut popped = Vec::with_capacity(limit.min(64));
        let mut tx_total = head.as_ref().map_or(0, |b| b.transactions.len());
        let first_pop_offset = usize::from(has_head);
        for offset in first_pop_offset..limit {
            let height = start_index.saturating_add(offset as u32);
            if height > header_height {
                break;
            }
            let next = self.cache.pop_unverified(height).or_else(|| {
                allow_verified_cache
                    .then(|| self.cache.take_verified_at_index(height))
                    .flatten()
            });
            let Some(retained) = next else {
                break;
            };
            let next_txs = retained.block.transactions.len();
            if (has_head || !popped.is_empty())
                && tx_total.saturating_add(next_txs) > MAX_SYNC_WRITE_BACK_TXS
            {
                self.cache.admit_unverified(
                    retained.block.clone(),
                    retained.hash,
                    Some(retained),
                    self.ledger.as_ref(),
                );
                break;
            }
            tx_total = tx_total.saturating_add(next_txs);
            popped.push(retained);
        }

        if popped.is_empty() {
            return None;
        }
        if !has_head && popped.len() == 1 {
            let retained = popped.into_iter().next().expect("len 1");
            self.cache.admit_unverified(
                retained.block.clone(),
                retained.hash,
                Some(retained),
                self.ledger.as_ref(),
            );
            return None;
        }

        let context_for_verify = Arc::clone(context);
        let verify_base = start_index.saturating_add(first_pop_offset as u32);
        let head_for_overlay = head.clone();
        let Ok((popped, overlay_admission)) = tokio::task::spawn_blocking(move || {
            let needs_overlay = head_for_overlay
                .as_ref()
                .is_some_and(|block| !block.transactions.is_empty())
                || popped
                    .iter()
                    .any(|retained| !retained.block.transactions.is_empty());
            let overlay_admission = if needs_overlay {
                admit_cached_run_against_advancing_overlay(
                    &popped,
                    verify_base,
                    head_for_overlay.as_deref(),
                    context_for_verify.as_ref(),
                )
            } else {
                CachedRunOverlayAdmission::Verdicts(
                    popped
                        .par_iter()
                        .enumerate()
                        .map(|(offset, retained)| {
                            let expected = verify_base.saturating_add(offset as u32);
                            neo_execution::ledger::admit_contiguous_cached_block(
                                &retained.block,
                                expected,
                                context_for_verify.as_ref(),
                            )
                        })
                        .collect(),
                )
            };
            (popped, overlay_admission)
        })
        .await
        else {
            warn!(
                target: "neo",
                start_index,
                "batch pre-verify blocking task failed"
            );
            return None;
        };

        let verdicts = match overlay_admission {
            CachedRunOverlayAdmission::Verdicts(verdicts) => verdicts,
            CachedRunOverlayAdmission::HeadOverlayFailed => {
                warn!(
                    target: "neo",
                    start_index,
                    count = popped.len(),
                    "coalesced head overlay apply failed; re-admitting cached successors"
                );
                for retained in popped {
                    self.cache.admit_unverified(
                        retained.block.clone(),
                        retained.hash,
                        Some(retained),
                        self.ledger.as_ref(),
                    );
                }
                return None;
            }
        };

        let first_invalid = verdicts.iter().position(|v| !v.is_accepted());
        let valid_end = first_invalid.unwrap_or(popped.len());
        let mut accepted = Vec::with_capacity(valid_end);
        let mut iter = popped.into_iter().enumerate();
        while let Some((idx, retained)) = iter.next() {
            if idx < valid_end {
                accepted.push(retained);
            } else if idx == valid_end {
                let bad_height = retained.block.index();
                warn!(
                    target: "neo",
                    index = bad_height,
                    "batch pre-verify: dropping invalid cached block"
                );
                drop(retained);
                if !self.cache.contains_unverified_height(bad_height) {
                    let _ = context.task_manager.release_block_heights(vec![bad_height]);
                }
                for (_, tail) in iter {
                    self.cache.admit_unverified(
                        tail.block.clone(),
                        tail.hash,
                        Some(tail),
                        self.ledger.as_ref(),
                    );
                }
                break;
            }
        }

        if accepted.is_empty() {
            return if has_head { None } else { Some(Vec::new()) };
        }
        if !has_head && accepted.len() == 1 {
            let retained = accepted.into_iter().next().expect("len 1");
            self.cache.admit_unverified(
                retained.block.clone(),
                retained.hash,
                Some(retained),
                self.ledger.as_ref(),
            );
            return None;
        }

        let mut persisted_arcs: Vec<Arc<Block>> =
            Vec::with_capacity(usize::from(has_head) + accepted.len());
        if let Some(head_block) = head {
            persisted_arcs.push(head_block);
        }
        for retained in &accepted {
            persisted_arcs.push(Arc::clone(&retained.block));
        }
        let batch_end_height = persisted_arcs.last().map_or(start_index, |b| b.index());
        let catchup_lag = header_height.saturating_sub(batch_end_height);
        let mpt_defer_eligible = !context.event_bus().has_post_persist_subscribers()
            && !context
                .event_bus()
                .has_validated_root_persisted_subscribers();
        if mpt_defer_eligible
            && let Some(handlers) = system.state_commit_handlers()
            && handlers.can_defer_mpt_for_catchup()
            && catchup_lag > CATCHUP_DEFER_MPT_LAG_BLOCKS
        {
            handlers.set_catchup_defer_mpt(true);
        }
        let exec_blocks = persisted_arcs.clone();
        let started = std::time::Instant::now();
        let system_for_batch = Arc::clone(&system);
        let batch_result = match tokio::task::spawn_blocking(move || {
            system_for_batch.persist_block_batch_arcs(exec_blocks)
        })
        .await
        {
            Ok(result) => result,
            Err(join_err) => Err(format!("batch persistence task failed: {join_err}")),
        };
        match batch_result {
            Ok(_) => {
                self.pipeline_perf.persisted(started.elapsed());
                if mpt_defer_eligible {
                    self.maybe_rebuild_deferred_mpt(context, batch_end_height, header_height)
                        .await;
                }
                if let Some(last) = accepted.pop()
                    && !self.cache.contains_verified(&last.hash)
                {
                    self.cache.insert_verified(last);
                }
                drop(accepted);
                self.handle_persist_completed_batch(&persisted_arcs).await;
                Some(persisted_arcs)
            }
            Err(error) => {
                self.pipeline_perf.persisted(started.elapsed());
                let poisoned = system.is_persistence_poisoned();
                let first_index = persisted_arcs.first().map_or(0, |b| b.index());
                warn!(
                    target: "neo",
                    %error,
                    index = first_index,
                    count = persisted_arcs.len(),
                    poisoned,
                    "failed to persist block batch via NeoSystem"
                );
                self._local_persist_failures.fetch_add(1, Ordering::Relaxed);
                if !poisoned {
                    let bus = context.event_bus();
                    for block in persisted_arcs {
                        bus.publish_persist_failed(PersistFailed {
                            block,
                            error: error.clone(),
                        });
                    }
                }
                None
            }
        }
    }

    async fn maybe_rebuild_deferred_mpt(
        &self,
        context: &Arc<NeoSystemContext>,
        tip_height: u32,
        header_height: u32,
    ) {
        if header_height.saturating_sub(tip_height) > CATCHUP_REBUILD_MPT_WITHIN_BLOCKS {
            return;
        }
        let Some(system) = context.neo_system() else {
            return;
        };
        let Some(handlers) = system.state_commit_handlers() else {
            return;
        };
        if !handlers.can_defer_mpt_for_catchup() {
            return;
        }
        let needs_rebuild = handlers.needs_mpt_rebuild()
            || handlers
                .current_root_index()
                .is_some_and(|cur| cur < tip_height);
        if !needs_rebuild {
            return;
        }
        let store = system.store();
        let state_store = context.state_store_typed().ok().flatten();
        let handlers_for_rebuild = Arc::clone(&handlers);
        let rebuild_res = tokio::task::spawn_blocking(move || {
            handlers_for_rebuild.rebuild_deferred_mpt_at_tip(
                &store,
                state_store.as_ref(),
                tip_height,
            )
        })
        .await;
        match rebuild_res {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                warn!(
                    target: "neo",
                    tip_height,
                    error = %err,
                    "deferred catch-up MPT rebuild failed; will retry"
                );
            }
            Err(join_err) => {
                warn!(
                    target: "neo",
                    tip_height,
                    error = %join_err,
                    "deferred catch-up MPT rebuild task panicked; will retry"
                );
            }
        }
    }
}

/// Result of admitting a coalesced cached run against a verification overlay.
enum CachedRunOverlayAdmission {
    Verdicts(Vec<PersistenceAdmission>),
    /// Applying the coalesced P2P head onto the overlay failed. Successors
    /// were not judged and must be returned to the unverified cache.
    HeadOverlayFailed,
}

/// Sequentially admits a coalesced run against a snapshot that advances after
/// each accepted block, matching C# `Block.Verify` (tip = H-1 for height H).
fn admit_cached_run_against_advancing_overlay(
    popped: &[RetainedBlock],
    verify_base: u32,
    head: Option<&Block>,
    context: &NeoSystemContext,
) -> CachedRunOverlayAdmission {
    let Some(system) = context.neo_system() else {
        return CachedRunOverlayAdmission::Verdicts(vec![
            PersistenceAdmission::VerificationFailed;
            popped.len()
        ]);
    };
    let overlay = system.open_verification_overlay();
    if let Some(head) = head
        && system
            .apply_block_to_verification_overlay(&overlay, head)
            .is_err()
    {
        return CachedRunOverlayAdmission::HeadOverlayFailed;
    }

    let mut verdicts = Vec::with_capacity(popped.len());
    let mut failed = false;
    for (offset, retained) in popped.iter().enumerate() {
        if failed {
            verdicts.push(PersistenceAdmission::VerificationFailed);
            continue;
        }
        let expected = verify_base.saturating_add(offset as u32);
        let port = OverlayAdmissionPort {
            context,
            snapshot: overlay.snapshot(),
        };
        let verdict =
            neo_execution::ledger::admit_contiguous_cached_block(&retained.block, expected, &port);
        if !verdict.is_accepted() {
            failed = true;
            verdicts.push(verdict);
            continue;
        }
        if offset + 1 < popped.len()
            && system
                .apply_block_to_verification_overlay(&overlay, &retained.block)
                .is_err()
        {
            failed = true;
            verdicts.push(PersistenceAdmission::VerificationFailed);
            continue;
        }
        verdicts.push(verdict);
    }
    CachedRunOverlayAdmission::Verdicts(verdicts)
}
