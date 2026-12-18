use super::*;
use neo_ledger::PersistenceAdmission;
use rayon::prelude::*;

/// Maximum contiguous blocks coalesced into one write-back transaction during sync.
const MAX_SYNC_WRITE_BACK_BLOCKS: usize = 512;

/// Transaction ceiling per coalesced write-back batch to keep overlay memory bounded.
const MAX_SYNC_WRITE_BACK_TXS: usize = 4096;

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
                let payload_block = block.to_payload_block();
                context
                    .memory_pool()
                    .lock()
                    .update_pool_for_block_persisted(
                        &payload_block,
                        snapshot,
                        settings.as_ref(),
                        header_backlog_present,
                    );
            }
            context.forget_rejections();

            // TaskManager depends on persist notifications to release per-peer
            // block queues and request subsequent ranges.
            context
                .actor_system
                .event_stream()
                .publish(PersistCompleted {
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
                let mempool = context.memory_pool();
                let mut pool = mempool.lock();
                for block in blocks {
                    let payload_block = block.to_payload_block();
                    pool.update_pool_for_block_persisted(
                        &payload_block,
                        snapshot,
                        settings.as_ref(),
                        header_backlog_present,
                    );
                }
            }
            context.forget_rejections();
            let stream = context.actor_system.event_stream();
            for block in blocks {
                stream.publish(PersistCompleted {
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
        if max_blocks < 2
            || start_index >= header_height
            || context.memory_pool().lock().count() > 0
        {
            return None;
        }
        let next_idx = start_index.saturating_add(1);
        if !self.cache.contains_unverified_height(start_index)
            || (!allow_verified_cache && !self.cache.contains_unverified_height(next_idx))
        {
            return None;
        }
        let system = context.neo_system()?;

        let limit = max_blocks.min(MAX_SYNC_WRITE_BACK_BLOCKS);
        let mut popped = Vec::with_capacity(limit.min(64));
        let mut tx_total = 0usize;
        for offset in 0..limit {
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
            if !popped.is_empty() && tx_total.saturating_add(next_txs) > MAX_SYNC_WRITE_BACK_TXS {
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
        if popped.len() == 1 {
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
        let Ok((popped, verdicts)) = tokio::task::spawn_blocking(move || {
            let verdicts: Vec<PersistenceAdmission> = popped
                .par_iter()
                .enumerate()
                .map(|(offset, retained)| {
                    let expected = start_index.saturating_add(offset as u32);
                    neo_ledger::admit_contiguous_cached_block(
                        &retained.block,
                        expected,
                        context_for_verify.as_ref(),
                    )
                })
                .collect();
            (popped, verdicts)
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

        let first_invalid = verdicts.iter().position(|v| !v.is_accepted());
        let valid_end = first_invalid.unwrap_or(popped.len());
        let mut accepted = Vec::with_capacity(valid_end);
        let mut iter = popped.into_iter().enumerate();
        while let Some((idx, retained)) = iter.next() {
            if idx < valid_end {
                accepted.push(retained);
            } else if idx == valid_end {
                warn!(
                    target: "neo",
                    index = retained.block.index(),
                    "batch pre-verify: dropping invalid cached block"
                );
                drop(retained);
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
            return Some(Vec::new());
        }
        if accepted.len() == 1 {
            let retained = accepted.into_iter().next().expect("len 1");
            self.cache.admit_unverified(
                retained.block.clone(),
                retained.hash,
                Some(retained),
                self.ledger.as_ref(),
            );
            return None;
        }

        let persisted_arcs: Vec<Arc<Block>> =
            accepted.iter().map(|r| Arc::clone(&r.block)).collect();
        let exec_blocks: Vec<Block> = persisted_arcs.iter().map(|b| (**b).clone()).collect();
        let started = std::time::Instant::now();
        let system_for_batch = Arc::clone(&system);
        let batch_result = match tokio::task::spawn_blocking(move || {
            system_for_batch.persist_block_batch(exec_blocks)
        })
        .await
        {
            Ok(result) => result,
            Err(join_err) => Err(format!("batch persistence task failed: {join_err}")),
        };
        match batch_result {
            Ok(_) => {
                self.pipeline_perf.persisted(started.elapsed());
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
                let first_index = persisted_arcs.first().map(|b| b.index()).unwrap_or(0);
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
                    let stream = context.actor_system.event_stream();
                    for block in persisted_arcs {
                        stream.publish(PersistFailed {
                            block,
                            error: error.clone(),
                        });
                    }
                }
                None
            }
        }
    }
}
