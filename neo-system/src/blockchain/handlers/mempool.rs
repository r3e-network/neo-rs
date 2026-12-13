use super::super::transaction::PersistedChain;
use super::*;

impl Blockchain {
    pub(in crate::blockchain) async fn handle_fill_memory_pool(
        &self,
        fill: FillMemoryPool,
        ctx: &ActorContext,
    ) {
        if let Some(context) = &self.system_context {
            let store_cache = context.store_cache();
            let settings = context.settings();
            let chain = PersistedChain::new(&store_cache, &settings);
            let memory_pool = context.memory_pool();
            let mut pool = memory_pool.lock();
            pool.invalidate_all_transactions();
            // Filling is best effort: every verdict but `Succeed` means an
            // admission gate refused the transaction, so it is skipped. The
            // transactions come from a block, not a peer, so refusals are not
            // reported to the admission observer.
            for tx in fill.transactions {
                pool.try_remove_unverified_tx(&tx.hash());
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

    pub(in crate::blockchain) async fn handle_reverify(
        &self,
        reverify: Reverify,
        ctx: &ActorContext,
    ) {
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
}
