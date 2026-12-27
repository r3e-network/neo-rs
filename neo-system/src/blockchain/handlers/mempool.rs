use super::super::transaction::PersistedChain;
use super::*;

impl Blockchain {
    pub(in crate::blockchain) fn handle_fill_memory_pool(
        &self,
        fill: FillMemoryPool,
        self_tx: &mpsc::Sender<BlockchainCommand>,
    ) {
        if let Some(context) = &self.system_context {
            // Pin before touching either queue. A closed reply tells the caller
            // the command did not run; FillCompleted carries no error variant.
            let Ok(store_cache) = context.try_read_snapshot_cache() else {
                return;
            };
            let settings = context.settings();
            let chain = PersistedChain::new(&store_cache, &settings);
            let memory_pool = context.memory_pool();
            let mut pool = memory_pool.lock();
            pool.invalidate_all_transactions();
            let mut deferred = false;
            for tx in fill.transactions {
                let hash = tx.hash();
                let previous = pool.try_get_with_verified(&hash);
                pool.try_remove_unverified_tx(&hash);
                let verdict =
                    crate::mempool::admit_transaction_unobserved(&mut pool, &tx, &chain, &settings);
                // A busy verifier and a witness cooldown share this verdict.
                // Preserve only an eligible original encoding for a later pass.
                if verdict == VerifyResult::UnableToVerify
                    && let Some((original, false)) = previous
                    && context
                        .tx_firewall()
                        .inspect_transaction(
                            &original,
                            neo_primitives::time_provider::unix_millis(),
                        )
                        .is_none()
                {
                    deferred |= pool.insert_unverified(Arc::unwrap_or_clone(original));
                }
            }

            let needs_idle = !deferred && pool.unverified_count() > 0;
            drop(pool);

            if needs_idle && let Err(error) = self_tx.try_send(BlockchainCommand::Idle) {
                tracing::debug!(
                    target: "neo",
                    %error,
                    "failed to enqueue idle reverify after filling memory pool"
                );
            }

            if let Some(reply) = fill.reply {
                let _ = reply.send(FillCompleted);
            }
        }
    }

    pub(in crate::blockchain) async fn handle_reverify(
        &self,
        reverify: Reverify,
        self_tx: &mpsc::Sender<BlockchainCommand>,
    ) {
        for item in reverify.inventories {
            match item.payload {
                InventoryPayload::Raw(inventory_type, payload) => {
                    let cache_key = InventoryCacheKey::new(inventory_type, &payload);
                    if let Some(cached) = self.inventory_cache_get(&cache_key).await {
                        self.handle_reverify_payload(cached, self_tx).await;
                        continue;
                    }

                    let decoded = match inventory_type {
                        InventoryType::Block => {
                            Self::deserialize_inventory::<neo_protocol::payloads::Block>(&payload)
                                .map(|payload_block| {
                                    let exec_block = payload_block;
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
                        self.handle_reverify_payload(payload, self_tx).await;
                    } else {
                        tracing::debug!(
                            target: "neo",
                            inventory_type = ?inventory_type,
                            "failed to deserialize payload during reverify"
                        );
                    }
                }
                payload => {
                    self.handle_reverify_payload(payload, self_tx).await;
                }
            }
        }
    }

    async fn handle_reverify_payload(
        &self,
        payload: InventoryPayload,
        self_tx: &mpsc::Sender<BlockchainCommand>,
    ) {
        match payload {
            InventoryPayload::Block(block) => {
                self.handle_block_inventory(block, false, None, None, self_tx)
                    .await;
            }
            InventoryPayload::Transaction(tx) => {
                if self
                    .system_context
                    .as_ref()
                    .is_some_and(|context| self.is_deep_catchup(context))
                {
                    return;
                }
                let _ = self.on_new_transaction(&tx);
            }
            InventoryPayload::Extensible(payload) => {
                self.handle_extensible_inventory(payload, false, None).await;
            }
            InventoryPayload::Raw(_, _) => {}
        }
    }
}
