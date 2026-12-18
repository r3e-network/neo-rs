use super::*;

impl Blockchain {
    pub(in crate::blockchain) async fn handle_block_inventory(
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
        let sender_id = ctx.sender().map(|sender| sender.path().to_string());
        let mut result = self
            .on_new_block_from_sender(Arc::clone(&block), true, relay, sender_id)
            .await;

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

    pub(in crate::blockchain) async fn handle_extensible_inventory(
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

    pub(in crate::blockchain) async fn handle_preverify_completed(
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
            self.on_preverified_transaction(&task.transaction)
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
        // Matching C# Blockchain.OnNewExtensible, suppress EventStream publication
        // for rejected ExtensiblePayloads so downstream consumers (e.g. dBFT) never
        // process failed payloads. Callers waiting via `ctx.sender()` still receive
        // the terminal outcome above.
        if inventory_type != InventoryType::Extensible || result == VerifyResult::Succeed {
            context.actor_system.event_stream().publish(outcome);
        }
    }
}
