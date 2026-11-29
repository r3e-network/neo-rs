//
// handlers.rs - Message handlers for Blockchain actor
//

use super::*;
use rayon::prelude::*;

impl Blockchain {
    /// Derives the block hash for persist/inventory handling, warning with the
    /// given message when derivation fails. Returns `(index, hash)` so callers
    /// can short-circuit their own flow on `None`.
    fn block_hash_with_warn(block: &Block, message: &str) -> Option<(u32, UInt256)> {
        let index = block.index();
        match Self::try_block_hash(block) {
            Ok(hash) => Some((index, hash)),
            Err(error) => {
                tracing::warn!(
                    target: "neo",
                    error = %error,
                    index,
                    "{message}"
                );
                None
            }
        }
    }

    fn has_header_backlog(&self, context: &NeoSystemContext) -> bool {
        context.header_cache().count() > 0 || self.ledger.has_future_headers()
    }

    fn find_tip_in_store(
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

    pub(super) async fn handle_persist_completed(&self, persist: PersistCompleted) {
        let started = std::time::Instant::now();
        self.complete_persist(persist).await;
        self.pipeline_perf.completed(started.elapsed());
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
            context.forget_rejections();
        }

        if let Some(context) = &self.system_context {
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

    pub(super) fn handle_headers(&self, headers: Vec<Arc<Block>>) {
        if headers.is_empty() {
            return;
        }

        let Some(context) = &self.system_context else {
            return;
        };

        let header_cache = context.header_cache();
        let store_cache = context.store_cache();
        let settings = context.settings();
        let current_height = context.ledger().current_height();
        let header_height = header_cache
            .last()
            .map_or(current_height, |header| header.index());

        // Collect the contiguous run that extends the header chain. Each header
        // is the predecessor of the next one, so the whole run can be verified
        // before any of it enters the cache.
        let mut run: Vec<Header> = Vec::with_capacity(headers.len());
        for block in headers {
            let header = block.to_payload_block().header;
            let index = header.index();
            let expected = run
                .last()
                .map_or(header_height, |previous| previous.index())
                .saturating_add(1);
            // Headers already known are skipped; a gap waits for the missing ones.
            if index < expected {
                continue;
            }
            if index > expected {
                break;
            }
            run.push(header);
        }
        if run.is_empty() {
            return;
        }

        let started = std::time::Instant::now();
        // Witness verification is one signature check per header and does not
        // depend on its neighbours, so the run is spread over the thread pool.
        // The first header is checked against the cached tip (or the store when
        // the cache is empty), the rest against the header before them.
        let cached_prev = header_cache.last();
        if cached_prev.is_none() {
            tracing::debug!(
                target: "neo",
                index = run[0].index(),
                "header_cache empty, falling back to full verification"
            );
        }
        let settings = settings.as_ref();
        let verified: Vec<bool> = run
            .par_iter()
            .enumerate()
            .map(|(position, header)| match position.checked_sub(1) {
                Some(previous) => {
                    neo_ledger::verify_header_after(&run[previous], header, settings, &store_cache)
                }
                None => match &cached_prev {
                    Some(previous) => {
                        neo_ledger::verify_header_after(previous, header, settings, &store_cache)
                    }
                    None => neo_ledger::verify_header(header, settings, &store_cache),
                },
            })
            .collect();
        self.pipeline_perf.headers(started.elapsed());

        // The chain only grows up to the first header that failed, exactly as
        // if the run had been verified one header at a time.
        for (header, ok) in run.into_iter().zip(verified) {
            if !ok || !header_cache.add(header) {
                break;
            }
        }
    }

    pub(super) async fn handle_import(&self, import: Import, ctx: &ActorContext) {
        let Some(context) = &self.system_context else {
            tracing::debug!(target: "neo", "import requested before system context attached");
            if let Some(sender) = ctx.sender() {
                let _ = sender.tell(ImportResult::failed(None, ImportError::SystemUnavailable));
            }
            return;
        };

        let settings = context.settings();
        let store_cache = context.store_cache();
        let ledger_contract = LedgerContract::new();
        let mut current_height = ledger_contract
            .current_index(&store_cache)
            .unwrap_or_else(|_| context.ledger().current_height());

        // The reported result must never run ahead of the durable store: a block
        // only becomes the "last committed block" after persistence succeeded.
        let mut last_committed: Option<Arc<Block>> = None;
        let mut failure: Option<ImportError> = None;
        for block in import.blocks {
            let index = block.index();
            match classify_import_block(current_height, index) {
                ImportDisposition::AlreadySeen => continue,
                ImportDisposition::FutureGap => {
                    tracing::warn!(
                        target: "neo",
                        expected = current_height + 1,
                        actual = index,
                        "import block out of sequence"
                    );
                    failure = Some(ImportError::FutureGap {
                        index,
                        expected: current_height.saturating_add(1),
                    });
                    break;
                }
                ImportDisposition::NextExpected => {}
            }

            // Body integrity is enforced for every imported block. A trusted
            // import (`verify == false`) skips *header* verification, as C#
            // `Blockchain.OnImport(blocks, verify: false)` does; it does not
            // skip checking that the supplied body is the one the header
            // commits to. Import carries already-typed blocks, so nothing else
            // guarantees they went through the wire decoder.
            let payload_block = match neo_ledger::verify_execution_block_integrity(&block) {
                Ok(payload_block) => payload_block,
                Err(error) => {
                    tracing::warn!(
                        target: "neo",
                        height = index,
                        %error,
                        "import block failed body integrity check"
                    );
                    failure = Some(ImportError::VerificationFailure { index });
                    break;
                }
            };

            if import.verify
                && !neo_ledger::verify_block(&payload_block, settings.as_ref(), &store_cache)
            {
                tracing::warn!(
                    target: "neo",
                    height = index,
                    "import block failed verification"
                );
                failure = Some(ImportError::VerificationFailure { index });
                break;
            }

            if !self.persist_block_via_system(&block) {
                tracing::warn!(
                    target: "neo",
                    height = index,
                    "stopping import after block persist failure"
                );
                failure = Some(ImportError::PersistenceFailure { index });
                break;
            }

            // Durable commit confirmed: only now may the import advance.
            last_committed = Some(Arc::clone(&block));
            self.handle_persist_completed(PersistCompleted {
                block: block.clone(),
            })
            .await;
            current_height = index;
        }

        let result = match (last_committed, failure) {
            (block, Some(error)) => ImportResult::failed(block, error),
            (Some(block), None) => ImportResult::succeeded(block),
            // Every requested block was already present: nothing new to report.
            (None, None) => ImportResult::failed(None, ImportError::AlreadyComplete),
        };

        if let Some(sender) = ctx.sender() {
            let _ = sender.tell(result);
        }
    }

    pub(super) async fn handle_fill_memory_pool(&self, fill: FillMemoryPool, ctx: &ActorContext) {
        if let Some(context) = &self.system_context {
            let store_cache = context.store_cache();
            let settings = context.settings();
            let chain = super::transaction::PersistedChain::new(&store_cache, &settings);
            let memory_pool = context.memory_pool();
            let mut pool = memory_pool.lock();
            pool.invalidate_all_transactions();
            // Filling is best effort: every verdict but `Succeed` means an
            // admission gate refused the transaction, so it is skipped. The
            // transactions come from a block, not a peer, so refusals are not
            // reported to the admission observer.
            for tx in fill.transactions {
                let _ =
                    neo_mempool::admit_transaction_unobserved(&mut pool, &tx, &chain, &settings);
            }

            let needs_idle = pool.unverified_count() > 0;
            drop(pool);

            if needs_idle && let Err(error) = ctx.self_ref().tell(BlockchainCommand::Idle) {
                tracing::debug!(
                    target: "neo",
                    %error,
                    "failed to enqueue idle reverify after filling memory pool"
                );
            }

            if let Some(sender) = ctx.sender() {
                let _ = sender.tell(FillCompleted);
            }
        }
    }

    pub(super) async fn handle_reverify(&self, reverify: Reverify, ctx: &ActorContext) {
        for item in reverify.inventories {
            match item.payload {
                InventoryPayload::Raw(inventory_type, payload) => {
                    let cache_key = InventoryCacheKey::new(inventory_type, &payload);
                    if let Some(cached) = self.inventory_cache_get(&cache_key).await {
                        self.handle_reverify_payload(cached, ctx).await;
                        continue;
                    }

                    let decoded = match inventory_type {
                        InventoryType::Block => {
                            Self::deserialize_inventory::<neo_protocol::payloads::Block>(&payload)
                                .map(|payload_block| {
                                    let exec_block = Block::from(&payload_block);
                                    InventoryPayload::Block(Arc::new(exec_block))
                                })
                        }
                        InventoryType::Transaction => {
                            Self::deserialize_inventory::<Transaction>(&payload)
                                .map(InventoryPayload::Transaction)
                        }
                        InventoryType::Consensus | InventoryType::Extensible => {
                            Self::deserialize_inventory::<ExtensiblePayload>(&payload)
                                .map(InventoryPayload::Extensible)
                        }
                    };

                    if let Some(payload) = decoded {
                        self.inventory_cache_insert(cache_key, payload.clone())
                            .await;
                        self.handle_reverify_payload(payload, ctx).await;
                    } else {
                        tracing::debug!(
                            target: "neo",
                            inventory_type = ?inventory_type,
                            "failed to deserialize payload during reverify"
                        );
                    }
                }
                payload => {
                    self.handle_reverify_payload(payload, ctx).await;
                }
            }
        }
    }

    async fn handle_reverify_payload(&self, payload: InventoryPayload, ctx: &ActorContext) {
        match payload {
            InventoryPayload::Block(block) => {
                if let Err(error) = self.handle_block_inventory(block, false, ctx).await {
                    tracing::debug!(
                        target: "neo",
                        %error,
                        "failed to reverify block inventory"
                    );
                }
            }
            InventoryPayload::Transaction(tx) => {
                let _ = self.on_new_transaction(&tx);
            }
            InventoryPayload::Extensible(payload) => {
                if let Err(error) = self.handle_extensible_inventory(payload, false, ctx).await {
                    tracing::debug!(
                        target: "neo",
                        %error,
                        "failed to reverify extensible payload"
                    );
                }
            }
            InventoryPayload::Raw(_, _) => {}
        }
    }

    pub(super) async fn handle_block_inventory(
        &self,
        block: Arc<Block>,
        relay: bool,
        ctx: &ActorContext,
    ) -> ActorResult {
        let Some((index, hash)) = Self::block_hash_with_warn(
            block.as_ref(),
            "block hash computation failed, rejecting inventory",
        ) else {
            return Ok(());
        };

        // Every inbound block is verified. The former `pre_verified` opt-out was
        // never set by any producer and would have skipped state-dependent
        // validation on the persistence path.
        let persist_failures_before = self.local_persist_failures();
        let mut result = self.on_new_block(Arc::clone(&block), true).await;

        // `on_new_block` reports a failed store commit as `Invalid`, which would
        // blame the peer for a transient local storage problem. Separate the two
        // by observing whether a local persistence attempt failed.
        if result == VerifyResult::Invalid
            && self.local_persist_failures() != persist_failures_before
        {
            tracing::warn!(
                target: "neo",
                index,
                %hash,
                "inventory block rejected by a local persistence failure, not by validation"
            );
            result = VerifyResult::LocalFailure;
        }

        // Opportunistically drain unverified cache inline. Scheduling via
        // self_ref().tell() can silently fail when the mailbox is full (try_send),
        // so we call handle_drain_unverified directly to ensure the next-to-persist
        // block gets processed immediately.
        if let Some(context) = &self.system_context {
            let current_height = context.ledger().current_height();
            let next_index = current_height.saturating_add(1);
            if self.cache.contains_unverified_height(next_index) {
                self.handle_drain_unverified(ctx).await;
            }
        }

        if let Some(context) = &self.system_context {
            let inventory = if relay && result == VerifyResult::Succeed {
                Some(RelayInventory::Block(block.to_payload_block()))
            } else {
                None
            };

            self.publish_inventory_relay_result(
                context,
                hash,
                InventoryType::Block,
                Some(index),
                result,
                relay,
                inventory,
                ctx,
            );
        }

        Ok(())
    }

    pub(super) async fn handle_extensible_inventory(
        &self,
        mut payload: ExtensiblePayload,
        relay: bool,
        ctx: &ActorContext,
    ) -> ActorResult {
        let hash = match payload.try_hash() {
            Ok(hash) => hash,
            Err(error) => {
                tracing::warn!(
                    target: "neo",
                    error = %error,
                    "extensible payload hash computation failed, rejecting inventory"
                );
                return Ok(());
            }
        };

        let result = self.on_new_extensible(payload.clone()).await;

        if let Some(context) = &self.system_context {
            let inventory = if relay && result == VerifyResult::Succeed {
                Some(RelayInventory::Extensible(payload.clone()))
            } else {
                None
            };

            self.publish_inventory_relay_result(
                context,
                hash,
                InventoryType::Extensible,
                None,
                result,
                relay,
                inventory,
                ctx,
            );
        }

        Ok(())
    }

    pub(super) async fn handle_idle(&self, ctx: &ActorContext) {
        if let Some(system_context) = &self.system_context {
            let store_cache = system_context.store_cache();
            let settings = system_context.settings();
            let snapshot = store_cache.data_cache();
            let header_backlog = self.has_header_backlog(system_context);
            let more_pending = system_context
                .memory_pool()
                .lock()
                .reverify_top_unverified_transactions(
                    MAX_TX_TO_REVERIFY_PER_IDLE,
                    snapshot,
                    &settings,
                    header_backlog,
                );

            if more_pending && let Err(error) = ctx.self_ref().tell(BlockchainCommand::Idle) {
                tracing::debug!(
                    target: "neo",
                    %error,
                    "failed to enqueue idle reverify continuation"
                );
            }
        }
    }

    pub(super) async fn handle_preverify_completed(
        &self,
        task: PreverifyCompleted,
        ctx: &ActorContext,
    ) {
        let Some(context) = &self.system_context else {
            tracing::debug!(
                target: "neo",
                "preverify completed before system context attached; ignoring"
            );
            return;
        };

        let result = if task.result == VerifyResult::Succeed {
            self.on_new_transaction(&task.transaction)
        } else {
            task.result
        };

        let tx_hash = match task.transaction.try_hash() {
            Ok(hash) => hash,
            Err(error) => {
                tracing::warn!(
                    target: "neo",
                    error = %error,
                    "transaction hash computation failed after preverification"
                );
                return;
            }
        };

        // A refusal that judges the transaction is remembered until the next
        // block, so no peer can spend another verification on it.
        context.remember_rejection(tx_hash, result);

        self.publish_inventory_relay_result(
            context,
            tx_hash,
            InventoryType::Transaction,
            None,
            result,
            task.relay,
            if task.relay && result == VerifyResult::Succeed {
                Some(RelayInventory::Transaction(task.transaction.clone()))
            } else {
                None
            },
            ctx,
        );
    }

    fn publish_inventory_relay_result(
        &self,
        context: &Arc<NeoSystemContext>,
        hash: UInt256,
        inventory_type: InventoryType,
        block_index: Option<u32>,
        result: VerifyResult,
        relay: bool,
        inventory: Option<RelayInventory>,
        ctx: &ActorContext,
    ) {
        if relay
            && result == VerifyResult::Succeed
            && let Some(inv) = inventory
            && let Err(error) = context.local_node.relay_directly(inv, block_index)
        {
            tracing::debug!(
                target: "neo",
                %error,
                "failed to record relay broadcast"
            );
        }

        // Publish relay result through plugin event system
        //
        // The relay result indicates whether the inventory (block/transaction)
        // was successfully relayed to the network. This event enables:
        // - RPC monitoring of broadcast status
        // - Plugin tracking of network propagation
        // - Debugging relay failures
        //
        // For transactions, we already publish TransactionReceived below.
        // For blocks, relay success is implicit in block acceptance.
        // Additional relay-specific events can be added to PluginEvent enum if needed.

        if result == VerifyResult::Succeed && matches!(inventory_type, InventoryType::Transaction) {
            context.broadcast_plugin_event(PluginEvent::TransactionReceived {
                tx_hash: hash.to_string(),
            });
        }

        // Preserve inventory identity for consumers that must resume work only
        // after verification (notably dBFT, which retrieves the cached payload).
        let outcome = crate::network::p2p::ports::RelayOutcome {
            inventory_type,
            hash,
            block_index,
            result,
        };
        if let Some(sender) = ctx.sender() {
            // A caller that supplied a responder is waiting for the terminal
            // verification result, not merely for an event-stream notification.
            // Use the neutral outcome type so the system layer stays independent
            // of RPC response formatting.
            if let Err(error) = sender.tell(outcome.clone()) {
                tracing::debug!(
                    target: "neo",
                    %error,
                    "failed to deliver inventory verification result to caller"
                );
            }
        }
        context.actor_system.event_stream().publish(outcome);
    }

    pub(super) async fn handle_relay_result(&self, _result: neo_ledger::RelayResult<()>) {}

    pub(super) async fn initialize(&self) {
        let Some(context) = &self.system_context else {
            tracing::debug!(target: "neo", "blockchain initialize requested before context attached");
            return;
        };

        // Repairs write into the writer snapshot owned by this cache, so the
        // binding must stay mutable: staging alone leaves the store untouched.
        let mut store_cache = context.store_cache();
        let ledger_contract = LedgerContract::new();
        let persisted_index = ledger_contract.current_index(&store_cache).unwrap_or(0);
        let persisted_hash = ledger_contract
            .current_hash(&store_cache)
            .unwrap_or_else(|_| UInt256::zero());
        let has_block_one = ledger_contract
            .get_block_hash_by_index(&store_cache, 1)
            .ok()
            .flatten()
            .is_some();

        if persisted_index == 0 && has_block_one {
            if let Some((tip_index, tip_hash)) =
                Self::find_tip_in_store(&ledger_contract, &store_cache)
            {
                let staged = {
                    let snapshot = store_cache.data_cache();
                    ledger_contract.set_current_block_state(snapshot, &tip_hash, tip_index)
                };
                if let Err(error) = staged {
                    tracing::warn!(
                        target: "neo",
                        %error,
                        tip_index,
                        "failed to stage persisted current block pointer repair"
                    );
                    return;
                }

                // Staging is not a repair: the write becomes durable only after
                // the cache is committed to the backing store.
                if let Err(error) = store_cache.try_commit() {
                    tracing::warn!(
                        target: "neo",
                        error = %error,
                        tip_index,
                        "failed to commit repaired persisted current block pointer"
                    );
                    return;
                }

                // The runtime ledger tip must agree with the pointer that is now
                // durable, otherwise in-memory height stays behind the store.
                context.ledger().record_tip(tip_index);
                tracing::warn!(
                    target: "neo",
                    repaired_index = tip_index,
                    repaired_hash = %tip_hash,
                    "repaired stale current block pointer from storage"
                );
                return;
            }

            tracing::warn!(
                target: "neo",
                "detected historical blocks in storage but could not locate tip; skipping genesis re-initialization"
            );
            return;
        }

        // Genesis block is already persisted by NeoSystem::new before the
        // Blockchain actor receives the Initialize command.  Attempting to
        // persist it a second time here would cause the state-service commit
        // handler to fire twice, producing duplicate MPT trie entries and an
        // incorrect state root.  We therefore only log the current state.
        tracing::debug!(
            target: "neo",
            persisted_index,
            persisted_hash = %persisted_hash,
            "blockchain actor initialized; genesis already persisted by NeoSystem"
        );
    }
}
