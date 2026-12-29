//
// block_processing.rs - Block processing logic for Blockchain actor
//

use super::*;
use tracing::instrument;

/// Maximum blocks to persist in a single drain pass.
/// After this many, the actor yields to process queued messages and
/// self-schedules another DrainUnverified to continue the sequence.
const DRAIN_BATCH_SIZE: usize = 512;

impl Blockchain {
    pub(in crate::blockchain) fn handle_evicted_blocks(
        &self,
        evicted: Vec<neo_execution::ledger::EvictedBlock>,
    ) {
        if evicted.is_empty() {
            return;
        }
        let mut seen_hashes = HashSet::with_capacity(evicted.len());
        let mut unique_hashes = Vec::with_capacity(evicted.len());
        let mut released_heights = Vec::new();
        {
            let mut replies = self.unverified_replies.lock();
            for ev in &evicted {
                replies.remove(&ev.entry_id);
                if seen_hashes.insert(ev.hash) {
                    unique_hashes.push(ev.hash);
                }
            }
        }
        {
            let mut senders = self.unverified_senders.lock();
            let mut checked_heights = HashSet::new();
            for ev in &evicted {
                if checked_heights.insert(ev.height)
                    && !self.cache.contains_unverified_height(ev.height)
                {
                    senders.remove(&ev.height);
                    released_heights.push(ev.height);
                }
            }
        }
        if let Some(context) = self.system_context.as_ref() {
            for hash in unique_hashes {
                let _ = context.task_manager.forget_hash(hash);
            }
            if !released_heights.is_empty() {
                let _ = context.task_manager.release_block_heights(released_heights);
            }
        }
    }

    pub(in crate::blockchain) fn penalize_rejected_unverified(
        &self,
        entry_id: u64,
        height: u32,
        hash: UInt256,
    ) {
        if let Some((_, _, tx)) = self.unverified_replies.lock().remove(&entry_id) {
            let _ = tx.try_send(neo_execution::ledger::RelayOutcome {
                inventory_type: InventoryType::Block,
                hash,
                block_index: Some(height),
                result: VerifyResult::Invalid,
            });
        }
    }

    pub(in crate::blockchain) fn clear_unverified_replies_for(
        &self,
        removed: Option<Vec<neo_execution::ledger::RetainedBlock>>,
    ) {
        let Some(removed) = removed else {
            return;
        };
        let mut replies = self.unverified_replies.lock();
        for entry in removed {
            replies.remove(&entry.entry_id);
        }
    }

    #[cfg(test)]
    #[instrument(name = "blockchain_process_block", skip(self, block), fields(height = block.index(), hash = tracing::field::Empty))]
    pub(super) async fn on_new_block(&self, block: Arc<Block>, verify: bool) -> VerifyResult {
        self.on_new_block_with_relay(block, verify, false).await
    }

    #[cfg(test)]
    #[instrument(name = "blockchain_process_block", skip(self, block), fields(height = block.index(), hash = tracing::field::Empty))]
    pub(super) async fn on_new_block_with_relay(
        &self,
        block: Arc<Block>,
        verify: bool,
        explicit_relay: bool,
    ) -> VerifyResult {
        self.on_new_block_from_sender(block, verify, explicit_relay, None, None)
            .await
    }

    #[instrument(name = "blockchain_process_block", skip(self, block, sender_id, reply_channel), fields(height = block.index(), hash = tracing::field::Empty))]
    pub(super) async fn on_new_block_from_sender(
        &self,
        block: Arc<Block>,
        verify: bool,
        explicit_relay: bool,
        sender_id: Option<String>,
        reply_channel: Option<mpsc::Sender<neo_execution::ledger::RelayOutcome>>,
    ) -> VerifyResult {
        let span = tracing::Span::current();
        let Some(context) = &self.system_context else {
            // Nothing was judged: without a context the block cannot even be
            // looked at, so the peer that sent it must not be blamed.
            return VerifyResult::LocalFailure;
        };

        let block_index = block.index();
        let hash = match Self::try_block_hash(block.as_ref()) {
            Ok(hash) => {
                span.record("hash", tracing::field::display(&hash));
                hash
            }
            Err(error) => {
                tracing::warn!(
                    target: "neo",
                    error = %error,
                    index = block_index,
                    "block hash computation failed, rejecting block"
                );
                return VerifyResult::Invalid;
            }
        };

        let header_cache = context.header_cache();

        let current_height = context.ledger().current_height();
        if header_cache
            .last()
            .is_some_and(|header| header.index() < current_height)
        {
            header_cache.remove_up_to(current_height);
        }
        let header_height = header_cache
            .last()
            .map_or(current_height, |header| header.index())
            .max(current_height);

        if block_index.is_multiple_of(10000) {
            tracing::info!(
                target: "neo",
                block_index,
                current_height,
                header_height,
                "on_new_block milestone"
            );
        }

        if block_index <= current_height {
            return VerifyResult::AlreadyExists;
        }

        // Body-integrity checks are state-independent and, unlike the `verify`
        // flag, always apply: block identity is the header hash, so a peer that
        // reuses a genuine signed header with a substituted transaction list
        // would otherwise reach persistence (and be relayed) with a merkle root
        // that commits to nothing in the node's state.
        //
        // Only the wire rules are enforced here (version, one header witness,
        // at most 65,535 transactions, no duplicates, merkle root). The
        // 512-transaction and 2 MiB limits are consensus *proposal* policy in
        // C# and are not checked on acceptance: a block the validators signed
        // must be accepted whatever its size, or this node stalls on a chain
        // every other node follows.
        if let Err(error) = neo_execution::ledger::verify_block_integrity(block.as_ref()) {
            tracing::warn!(
                target: "neo",
                index = block_index,
                %hash,
                %error,
                "block failed body integrity check"
            );
            return VerifyResult::Invalid;
        }

        if match header_height.checked_add(1) {
            Some(next_header_height) => block_index > next_header_height,
            None => false,
        } {
            let _ = self.add_unverified_block_from_sender(
                Arc::clone(&block),
                sender_id.as_deref(),
                reply_channel,
            );
            return VerifyResult::UnableToVerify;
        }

        if verify {
            let is_next_persistable = current_height.checked_add(1) == Some(block_index);
            let new_header = header_height.checked_add(1) == Some(block_index);
            let witness_differs = if new_header {
                false
            } else {
                let Some(header) = header_cache.get(block_index) else {
                    return VerifyResult::Invalid;
                };

                let cached_header_hash = match header.try_hash() {
                    Ok(hash) => hash,
                    Err(error) => {
                        tracing::warn!(
                            target: "neo",
                            error = %error,
                            index = block_index,
                            "cached header hash computation failed"
                        );
                        return VerifyResult::Invalid;
                    }
                };

                if cached_header_hash != hash {
                    tracing::warn!(
                        target: "neo",
                        index = block_index,
                        %hash,
                        "block hash does not match cached header"
                    );
                    return VerifyResult::Invalid;
                }

                // Header hashes do not cover witnesses. Check a different
                // witness even when its header hash matches the cached copy.
                header.witness != block.header.witness
            };

            // Body integrity was checked on this immutable block above.
            // Transaction checks need the state at H-1, which is available
            // only for the next block. Park future blocks for revalidation.
            let check_transactions = is_next_persistable && !block.transactions.is_empty();
            if new_header || witness_differs || check_transactions {
                let verify_block = Arc::clone(&block);
                let settings = context.settings();
                let store_cache = context.store_cache();
                let verify_headers = Arc::clone(&header_cache);
                let result = tokio::task::spawn_blocking(move || {
                    if new_header
                        && !neo_execution::ledger::verify_header_with_cache(
                            &verify_block.header,
                            &settings,
                            &store_cache,
                            &verify_headers,
                        )
                    {
                        return Err("header");
                    }
                    if witness_differs
                        && !neo_execution::ledger::verify_header_witness_v1(
                            &verify_block.header,
                            &settings,
                            store_cache.data_cache(),
                            Some(&verify_headers),
                            neo_execution::ledger::HEADER_VERIFY_GAS,
                        )
                    {
                        return Err("witness");
                    }
                    if check_transactions
                        && let Err((tx_index, result)) =
                            neo_execution::ledger::verify_block_transactions(
                                &verify_block.transactions,
                                &settings,
                                store_cache.data_cache(),
                            )
                    {
                        tracing::warn!(
                            target: "neo",
                            index = block_index,
                            %hash,
                            tx_index,
                            ?result,
                            "block transaction verification failed"
                        );
                        return Err("tx");
                    }
                    Ok(())
                })
                .await;
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(reason)) => {
                        if reason != "tx" {
                            tracing::warn!(target: "neo", index = block_index, %hash, reason,
                                "block verification failed against header cache");
                        }
                        return VerifyResult::Invalid;
                    }
                    Err(error) => {
                        tracing::warn!(target: "neo", index = block_index, %hash, %error,
                            "block verification task failed");
                        return VerifyResult::LocalFailure;
                    }
                }
            }
        }

        if self.cache.contains_verified(&hash) {
            return VerifyResult::AlreadyExists;
        }

        if current_height.checked_add(1) == Some(block_index) {
            // The chain needs this block now. It is persisted whether or not
            // the cache budget has room for it; nothing is evicted to keep an
            // entry that only marks the tip once the block is persisted.
            if let Some(retained) = self.cache.try_retain(Arc::clone(&block), hash) {
                self.cache.insert_verified(retained);
            }
            return if self
                .persist_block_sequence(Arc::clone(&block), header_height, explicit_relay)
                .await
            {
                VerifyResult::Succeed
            } else {
                // Persistence failed — remove from block cache so the block
                // can be retried if it arrives again (e.g. from another peer).
                self.cache.remove_verified(&hash);
                VerifyResult::Invalid
            };
        }

        if self.cache.verified_len() >= MAX_BLOCK_CACHE_SIZE {
            // Cache is full but this isn't the next block to persist.
            // Park it in the unverified cache so persist_block_sequence
            // can pick it up later, and return OutOfMemory (not Invalid)
            // so the task manager does not disconnect the peer.
            self.add_unverified_block_from_sender(
                Arc::clone(&block),
                sender_id.as_deref(),
                reply_channel,
            );
            return VerifyResult::OutOfMemory;
        }

        let (retained, evicted) =
            self.cache
                .retain_with_evictions(Arc::clone(&block), hash, self.ledger.as_ref());
        self.handle_evicted_blocks(evicted);
        let Some(retained) = retained else {
            // The budget is held by blocks the chain needs sooner than this
            // one, or the block is larger than the whole budget. It is not
            // kept and has to be fetched again; OutOfMemory (not Invalid)
            // keeps the peer from being blamed for it.
            tracing::debug!(
                target: "neo",
                index = block_index,
                %hash,
                "block cache budget cannot hold verified block, not caching it"
            );
            return VerifyResult::OutOfMemory;
        };
        self.cache.insert_verified(retained.clone());

        if header_height.checked_add(1) == Some(block_index) {
            header_cache.add(block.header.clone());
        }
        // Parked under the reservation the verified cache entry already
        // holds, so the block is charged once.
        let (_, _, evicted) = self.cache.admit_unverified_with_evictions(
            block.clone(),
            hash,
            Some(retained),
            self.ledger.as_ref(),
        );
        self.handle_evicted_blocks(evicted);
        if !explicit_relay
            && (current_height.checked_add(1) == Some(block_index) || block.transactions.is_empty())
            && block_index.saturating_add(99) >= header_height
        {
            let _ = context.local_node.relay_directly(
                RelayInventory::Block(block.as_ref().clone()),
                Some(block_index),
            );
        }
        VerifyResult::Succeed
    }

    #[cfg(test)]
    pub(super) fn add_unverified_block(&self, block: Arc<Block>) {
        self.add_unverified_block_from_sender(block, None, None);
    }

    pub(super) fn add_unverified_block_from_sender(
        &self,
        block: Arc<Block>,
        sender_id: Option<&str>,
        reply_channel: Option<mpsc::Sender<neo_execution::ledger::RelayOutcome>>,
    ) -> bool {
        let block_hash = match Self::try_block_hash(block.as_ref()) {
            Ok(hash) => hash,
            Err(error) => {
                warn!(
                    target: "neo",
                    error = %error,
                    index = block.index(),
                    "unverified block hash computation failed, dropping block"
                );
                return false;
            }
        };
        if let Some(sender) = sender_id {
            let height = block.index();
            let mut senders = self.unverified_senders.lock();
            if !self.cache.contains_unverified_height(height) {
                senders.remove(&height);
            }
            if let Some(height_senders) = senders.get(&height) {
                if height_senders.contains(sender)
                    || height_senders.len()
                        >= neo_execution::ledger::MAX_UNVERIFIED_CANDIDATES_PER_HEIGHT
                            .saturating_mul(4)
                {
                    return false;
                }
            } else if senders.len() >= neo_execution::ledger::MAX_UNVERIFIED_CACHE_SIZE
                && let Some(&highest) = senders.keys().next_back()
                && height >= highest
            {
                return false;
            }
        }
        let (admitted, entry_id, evicted) = self.cache.admit_unverified_with_evictions(
            block.clone(),
            block_hash,
            None,
            self.ledger.as_ref(),
        );
        self.handle_evicted_blocks(evicted);
        if !admitted {
            let height = block.index();
            if !self.cache.contains_unverified_height(height)
                && let Some(context) = self.system_context.as_ref()
            {
                let _ = context.task_manager.forget_hash(block_hash);
                let _ = context.task_manager.release_block_heights(vec![height]);
            }
        }
        if admitted
            && let Some(entry_id) = entry_id
            && let Some(tx) = reply_channel
        {
            let mut replies = self.unverified_replies.lock();
            if replies.len() < neo_execution::ledger::MAX_UNVERIFIED_CACHE_SIZE
                || replies.contains_key(&entry_id)
            {
                replies.insert(entry_id, (block.index(), block_hash, tx));
            }
        }
        if admitted && let Some(sender) = sender_id {
            let height = block.index();
            let mut senders = self.unverified_senders.lock();
            if senders.len() >= neo_execution::ledger::MAX_UNVERIFIED_CACHE_SIZE
                && !senders.contains_key(&height)
                && let Some(&highest) = senders.keys().next_back()
            {
                if height >= highest {
                    return true;
                }
                senders.remove(&highest);
            }
            senders.entry(height).or_default().insert(sender.to_owned());
        }
        admitted
    }

    fn relay_persisted_blocks_if_near_tip(
        &self,
        context: &NeoSystemContext,
        persisted_blocks: &[Arc<Block>],
        header_height: u32,
    ) {
        if persisted_blocks.is_empty() {
            return;
        }
        let time_per_block_ms =
            u64::try_from(context.time_per_block().as_millis()).unwrap_or(u64::MAX);
        const DEFAULT_MILLISECONDS_PER_BLOCK: u64 = 15_000;
        let extra_relaying_blocks = usize::try_from(
            DEFAULT_MILLISECONDS_PER_BLOCK.saturating_sub(time_per_block_ms) / 1_000,
        )
        .unwrap_or(0);
        let relay_window = 2usize.saturating_add(extra_relaying_blocks);
        let skip = persisted_blocks.len().saturating_sub(relay_window);
        for block in &persisted_blocks[skip..] {
            if block.index().saturating_add(99) >= header_height
                && let Err(error) = context.local_node.relay_directly(
                    RelayInventory::Block(block.as_ref().clone()),
                    Some(block.index()),
                )
            {
                tracing::debug!(
                    target: "neo",
                    index = block.index(),
                    %error,
                    "failed to relay near-tip persisted block"
                );
            }
        }
    }

    async fn persist_block_sequence(
        &self,
        block: Arc<Block>,
        header_height: u32,
        explicit_relay: bool,
    ) -> bool {
        let Some(context) = self.system_context.as_ref() else {
            return false;
        };
        let first_height = block.index();
        let mut next_index = first_height.saturating_add(1);
        let mut persisted_count = 0usize;
        let mut persisted_blocks = Vec::new();

        // When successor blocks are already staged in `cache.unverified`, coalesce
        // `first_height..=first_height + K` into one atomic MDBX write-back batch
        // without parking `block` in `cache.unverified` (which could evict `first_height + 1`
        // under a tight cache budget).
        let mut coalesced_first = false;
        if self.cache.contains_unverified_height(next_index)
            && let Some(batch) = self
                .try_persist_cached_batch_with_head(
                    Arc::clone(&block),
                    DRAIN_BATCH_SIZE,
                    context,
                    header_height,
                )
                .await
            && !batch.is_empty()
        {
            let count = batch.len();
            persisted_count = count;
            next_index = first_height.saturating_add(count as u32);
            persisted_blocks.extend(batch);
            coalesced_first = true;
        }

        if !coalesced_first {
            let first_succeeded = self.persist_block_via_system(&block).await;
            if first_succeeded {
                persisted_blocks.push(Arc::clone(&block));
                self.handle_persist_completed(PersistCompleted { block })
                    .await;
                persisted_count = 1;
            } else {
                return false;
            }
        }

        // Process subsequent blocks from the unverified cache
        loop {
            // Batch limit: yield control back to the actor so queued messages
            // (new InventoryBlock, headers, etc.) can be processed.
            // A DrainUnverified will continue the sequence.
            if persisted_count >= DRAIN_BATCH_SIZE {
                tracing::debug!(
                    target: "neo",
                    persisted_count,
                    next_index,
                    "persist_block_sequence: batch limit reached, yielding to actor"
                );
                break;
            }

            let remaining = DRAIN_BATCH_SIZE.saturating_sub(persisted_count);
            if let Some(batch) = self
                .try_persist_cached_batch(next_index, remaining, context, header_height, false)
                .await
            {
                let count = batch.len();
                if count == 0 {
                    // Candidate at `next_index` failed validation and was dropped; retry same index.
                    continue;
                }
                persisted_count = persisted_count.saturating_add(count);
                next_index = next_index.saturating_add(count as u32);
                persisted_blocks.extend(batch);
                tokio::task::yield_now().await;
                continue;
            }

            let Some(next) = self.cache.pop_unverified(next_index) else {
                break;
            };
            let next_block = Arc::clone(&next.block);

            // Blocks in the unverified cache were not validated when they
            // arrived. Validate against the verified header (or run full
            // verification) before committing state. Try any remaining fork
            // candidates at this height before giving up.
            if !self.verify_block_for_persistence(next_block.as_ref(), context) {
                warn!(
                    target: "neo",
                    index = next_block.index(),
                    "dropping unverified block that failed pre-persist verification"
                );
                self.cache.discard_verified_twin(&next);
                self.penalize_rejected_unverified(next.entry_id, next_block.index(), next.hash);
                let _ = context.task_manager.forget_hash(next.hash);
                if !self.cache.contains_unverified_height(next_block.index()) {
                    self.unverified_senders.lock().remove(&next_block.index());
                    let _ = context
                        .task_manager
                        .release_block_heights(vec![next_block.index()]);
                }
                continue;
            }

            let succeeded = self.persist_block_via_system(&next_block).await;
            if succeeded {
                // The new tip keeps the charge the block was parked with.
                if !self.cache.contains_verified(&next.hash) {
                    self.cache.insert_verified(next);
                }
                persisted_blocks.push(Arc::clone(&next_block));
                self.handle_persist_completed(PersistCompleted {
                    block: Arc::clone(&next_block),
                })
                .await;
                persisted_count += 1;
                if persisted_count.is_multiple_of(16) {
                    tokio::task::yield_now().await;
                }
            } else {
                self.cache.discard_verified_twin(&next);
                warn!(
                    target: "neo",
                    index = next_block.index(),
                    "stopping contiguous persistence sequence after block persist failure"
                );
                break;
            }
            next_index = next_index.saturating_add(1);
        }
        let to_relay = if explicit_relay {
            persisted_blocks.get(1..).unwrap_or(&[])
        } else {
            persisted_blocks.as_slice()
        };
        self.relay_persisted_blocks_if_near_tip(context, to_relay, header_height);
        true
    }

    /// Drain consecutive blocks from the unverified cache starting at current_height+1.
    /// Self-schedules another DrainUnverified if more blocks remain after the batch limit.
    /// This ensures persistence continues even when the specific InventoryBlock message
    /// for the next block is delayed behind stale messages in the actor mailbox.
    pub(super) async fn handle_drain_unverified(&self, self_tx: &mpsc::Sender<BlockchainCommand>) {
        let Some(context) = &self.system_context else {
            return;
        };

        let mut current_height = context.ledger().current_height();
        let header_height = context
            .header_cache()
            .last()
            .map_or(current_height, |header| header.index());
        let mut persisted = 0usize;
        let mut persisted_blocks = Vec::new();

        while persisted < DRAIN_BATCH_SIZE {
            let next_index = current_height.saturating_add(1);
            let remaining = DRAIN_BATCH_SIZE.saturating_sub(persisted);
            if let Some(batch) = self
                .try_persist_cached_batch(next_index, remaining, context, header_height, true)
                .await
            {
                let count = batch.len();
                if count == 0 {
                    continue;
                }
                current_height = next_index.saturating_add(count as u32 - 1);
                persisted = persisted.saturating_add(count);
                persisted_blocks.extend(batch);
                tokio::task::yield_now().await;
                continue;
            }

            // Try unverified cache first, then fall back to block cache.
            // Blocks may land in block_cache but miss the unverified cache
            // if they arrived as current_height+1 but persistence was busy.
            let next = self
                .cache
                .pop_unverified(next_index)
                .or_else(|| self.cache.take_verified_at_index(next_index));
            let Some(next) = next else {
                break;
            };
            let block = Arc::clone(&next.block);

            // The block may have come from the unverified cache (never
            // validated) or from the verified block cache. Re-check it against
            // the verified header chain before committing state.
            if !self.verify_block_for_persistence(block.as_ref(), context) {
                warn!(
                    target: "neo",
                    index = next_index,
                    "drain_unverified: block failed pre-persist verification"
                );
                self.cache.discard_verified_twin(&next);
                self.penalize_rejected_unverified(next.entry_id, next_index, next.hash);
                let _ = context.task_manager.forget_hash(next.hash);
                if !self.cache.contains_unverified_height(next_index) {
                    self.unverified_senders.lock().remove(&next_index);
                    let _ = context.task_manager.release_block_heights(vec![next_index]);
                }
                continue;
            }

            // Insert into block_cache for dedup only after verification. The
            // entry keeps the charge the block was cached with.
            let hash = next.hash;
            self.cache.insert_verified(next);

            let succeeded = self.persist_block_via_system(&block).await;
            if succeeded {
                persisted_blocks.push(Arc::clone(&block));
                self.handle_persist_completed(PersistCompleted {
                    block: Arc::clone(&block),
                })
                .await;
                current_height = next_index;
                persisted += 1;
                if persisted.is_multiple_of(16) {
                    tokio::task::yield_now().await;
                }
            } else {
                // Allow the block to be retried when it arrives again.
                self.cache.remove_verified(&hash);
                warn!(
                    target: "neo",
                    index = next_index,
                    "drain_unverified: block persist failed"
                );
                break;
            }
        }

        if persisted > 0 {
            self.relay_persisted_blocks_if_near_tip(
                context,
                &persisted_blocks,
                header_height.max(current_height),
            );
            // Twenty lines a second while a backlog drains; the "block pipeline"
            // report carries the rate at info level.
            tracing::debug!(
                target: "neo",
                persisted,
                current_height,
                "drain_unverified: persisted blocks from unverified cache"
            );
        }

        // If we hit the batch limit and the next block is available, schedule continuation
        if persisted >= DRAIN_BATCH_SIZE {
            let next_index = current_height.saturating_add(1);
            if self.cache.contains_unverified_height(next_index) {
                let _ = self_tx.try_send(BlockchainCommand::DrainUnverified);
            }
        }
    }

    pub(super) async fn on_new_extensible(&self, payload: ExtensiblePayload) -> VerifyResult {
        let Some(context) = &self.system_context else {
            return VerifyResult::Invalid;
        };

        let store_cache = context.store_cache();
        let settings = context.settings();
        let snapshot = store_cache.data_cache();

        self.ensure_extensible_witness_whitelist(settings.as_ref(), snapshot)
            .await;
        let whitelist = self._extensible_witness_white_list.read().await;

        if !payload.verify(settings.as_ref(), snapshot, &whitelist) {
            return VerifyResult::Invalid;
        }

        let Ok(current_height) = neo_execution::LedgerContract::new().current_index(snapshot)
        else {
            return VerifyResult::Invalid;
        };
        if current_height < payload.valid_block_start || current_height >= payload.valid_block_end {
            return VerifyResult::Invalid;
        }
        drop(whitelist);

        const MAX_EXTENSIBLE_WITNESS_GAS: i64 = 6_000_000;
        let verify_payload = payload.clone();
        let verify_settings = Arc::clone(&settings);
        let verify_store = context.store_cache();
        let witnesses_ok = tokio::task::spawn_blocking(move || {
            neo_execution::ledger::verify_witnesses(
                &verify_payload,
                verify_settings.as_ref(),
                verify_store.data_cache(),
                MAX_EXTENSIBLE_WITNESS_GAS,
                true,
            )
        })
        .await;
        match witnesses_ok {
            Ok(true) => {}
            Ok(false) => return VerifyResult::Invalid,
            Err(error) => {
                warn!(target: "neo", %error, "extensible witness verification task failed");
                return VerifyResult::Invalid;
            }
        }

        if payload.category == STATE_SERVICE_CATEGORY
            && let Err(err) = self.process_state_service_payload(context, &payload)
        {
            warn!(target: "neo", %err, "state service payload handling failed");
        }

        if let Err(err) = context.record_extensible(payload) {
            warn!(
                target: "neo",
                %err,
                "failed to record extensible payload"
            );
            return VerifyResult::Invalid;
        }
        VerifyResult::Succeed
    }

    async fn ensure_extensible_witness_whitelist(
        &self,
        settings: &ProtocolSettings,
        snapshot: &PersistenceDataCache,
    ) {
        let needs_rebuild = self._extensible_witness_white_list.read().await.is_empty();
        if !needs_rebuild {
            return;
        }

        let rebuilt = Self::build_extensible_witness_whitelist(settings, snapshot);
        let mut whitelist = self._extensible_witness_white_list.write().await;
        if whitelist.is_empty() {
            *whitelist = rebuilt;
        }
    }

    fn build_extensible_witness_whitelist(
        settings: &ProtocolSettings,
        snapshot: &PersistenceDataCache,
    ) -> std::collections::HashSet<UInt160> {
        use neo_execution::Contract;
        use neo_execution::helpers::NativeHelpers;
        use neo_execution::{NeoToken, Role, RoleManagement};

        let mut whitelist = std::collections::HashSet::new();
        let Ok(current_height) = LedgerContract::new().current_index(snapshot) else {
            // Corrupt tip pointer: do not build a genesis-height whitelist.
            return whitelist;
        };

        // Committee address (multi-sig).
        whitelist.insert(NativeHelpers::committee_address(settings, Some(snapshot)));

        // Consensus validators: BFT multi-sig address + individual signature contracts.
        let validators_count = usize::try_from(settings.validators_count.max(0)).unwrap_or(0);
        let validators = NeoToken::new()
            .get_next_block_validators_snapshot(snapshot, validators_count, settings)
            .unwrap_or_else(|_| settings.standby_validators());
        if !validators.is_empty() {
            whitelist.insert(NativeHelpers::get_bft_address(&validators));
            whitelist.extend(
                validators
                    .into_iter()
                    .map(|key| Contract::create_signature_contract(key).script_hash()),
            );
        }

        // State validators (optional): BFT multi-sig address + individual signature contracts.
        if let Ok(state_validators) = RoleManagement::new().get_designated_by_role_at(
            snapshot,
            Role::StateValidator,
            current_height,
        ) && !state_validators.is_empty()
        {
            whitelist.insert(NativeHelpers::get_bft_address(&state_validators));
            whitelist.extend(
                state_validators
                    .into_iter()
                    .map(|key| Contract::create_signature_contract(key).script_hash()),
            );
        }

        whitelist
    }

    pub(super) fn process_state_service_payload(
        &self,
        context: &Arc<NeoSystemContext>,
        payload: &ExtensiblePayload,
    ) -> Result<bool, CoreError> {
        if payload.data.is_empty() {
            return Ok(false);
        }

        // Neo.Plugins.StateService.Network.MessageType: Vote = 0, StateRoot = 1.
        if payload.data[0] != 1 {
            return Ok(false);
        }

        let mut reader = MemoryReader::new(&payload.data[1..]);
        let state_root = <StateRoot as Serializable>::deserialize(&mut reader)
            .map_err(|err| CoreError::invalid_data(err.to_string()))?;

        let Some(state_store) = context.state_store()? else {
            // State service is optional (plugin-like). When disabled, accept the payload but do not
            // attempt to validate or persist it.
            return Ok(true);
        };

        let (accepted, persisted) = state_store.on_new_state_root_status(state_root.clone());
        if persisted {
            context.event_bus().publish_validated_root_persisted(
                crate::state_service::ValidatedRootPersisted {
                    index: state_root.index,
                },
            );
        } else if !accepted {
            debug!(
                target: "state",
                index = state_root.index,
                "state service payload rejected by StateStore"
            );
        }
        Ok(accepted)
    }
}
