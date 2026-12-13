use super::*;

impl Blockchain {
    pub(in crate::blockchain) async fn handle_persist_completed(&self, persist: PersistCompleted) {
        let started = std::time::Instant::now();
        self.complete_persist(persist).await;
        self.pipeline_perf.completed(started.elapsed());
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

        if let Some(context) = &self.system_context {
            context.header_cache().remove_up_to(index);
        }

        self._extensible_witness_white_list.write().await.clear();
    }
}
