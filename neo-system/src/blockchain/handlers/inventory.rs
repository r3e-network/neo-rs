use super::*;

impl Blockchain {
    pub(in crate::blockchain) async fn handle_block_inventory(
        &self,
        block: Arc<Block>,
        relay: bool,
        sender_id: Option<u64>,
        reply: Option<RelayReply>,
        self_tx: &mpsc::Sender<BlockchainCommand>,
    ) {
        let Some((index, hash)) = Self::block_hash_with_warn(
            block.as_ref(),
            "block hash computation failed, rejecting inventory",
        ) else {
            return;
        };

        let persist_failures_before = self.local_persist_failures();
        let sender_key = sender_id.map(|id| id.to_string());
        let reply_channel = match &reply {
            Some(RelayReply::Channel(tx)) => Some(tx.clone()),
            _ => None,
        };
        let mut result = self
            .on_new_block_from_sender(Arc::clone(&block), true, relay, sender_key, reply_channel)
            .await;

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

        if let Some(context) = &self.system_context {
            let current_height = context.ledger().current_height();
            let next_index = current_height.saturating_add(1);
            if self.cache.contains_unverified_height(next_index) {
                self.handle_drain_unverified(self_tx).await;
            }
        }

        if let Some(context) = &self.system_context {
            let inventory = if relay && result == VerifyResult::Succeed {
                Some(RelayInventory::Block(block.as_ref().clone()))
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
                reply,
            );
        }
    }

    pub(in crate::blockchain) async fn handle_extensible_inventory(
        &self,
        mut payload: ExtensiblePayload,
        relay: bool,
        reply: Option<RelayReply>,
    ) {
        let hash = match payload.try_hash() {
            Ok(hash) => hash,
            Err(error) => {
                tracing::warn!(
                    target: "neo",
                    error = %error,
                    "extensible payload hash computation failed, rejecting inventory"
                );
                return;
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
                reply,
            );
        }
    }

    pub(in crate::blockchain) fn handle_preverify_completed(
        &self,
        task: PreverifyCompleted,
        reply: Option<RelayReply>,
    ) {
        let Some(context) = &self.system_context else {
            tracing::debug!(
                target: "neo",
                "preverify completed before system context attached; ignoring"
            );
            return;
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

        let result = if self.is_deep_catchup(context) {
            VerifyResult::UnableToVerify
        } else if task.result == VerifyResult::Succeed {
            self.on_preverified_transaction_classified(
                &task.transaction,
                task.classified_witnesses
                    .as_ref()
                    .map(neo_execution::ledger::ClassifiedWitnesses::as_slice),
            )
        } else if let Some(checked_height) = task.precheck_height {
            use neo_primitives::contains_transaction_type::ContainsTransactionType;
            match context.contains_transaction(&tx_hash) {
                ContainsTransactionType::ExistsInPool => VerifyResult::AlreadyInPool,
                ContainsTransactionType::ExistsInLedger => VerifyResult::AlreadyExists,
                ContainsTransactionType::NotExist => {
                    let signers: Vec<UInt160> = task
                        .transaction
                        .signers()
                        .iter()
                        .map(|s| s.account)
                        .collect();
                    if context.contains_conflict_hash(&tx_hash, &signers) {
                        VerifyResult::HasConflicts
                    } else if context.current_block_index() != checked_height {
                        self.on_new_transaction(&task.transaction)
                    } else {
                        task.result
                    }
                }
            }
        } else {
            task.result
        };

        context.remember_rejection_for_tx(&task.transaction, tx_hash, result);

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
            reply,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_inventory_relay_result(
        &self,
        context: &Arc<NeoSystemContext>,
        hash: UInt256,
        inventory_type: InventoryType,
        block_index: Option<u32>,
        result: VerifyResult,
        relay: bool,
        inventory: Option<RelayInventory>,
        reply: Option<RelayReply>,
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

        if result == VerifyResult::Succeed && matches!(inventory_type, InventoryType::Transaction) {
            tracing::debug!(
                target: "neo::events",
                tx_hash = %hash,
                "transaction received"
            );
        }

        let outcome = neo_p2p::p2p::ports::RelayOutcome {
            inventory_type,
            hash,
            block_index,
            result,
        };
        if let Some(reply) = reply {
            reply.deliver(outcome.clone());
        }
        // Matching C# Blockchain.OnNewExtensible, suppress bus publication for
        // rejected ExtensiblePayloads so downstream consumers (e.g. dBFT) never
        // process failed payloads.
        if inventory_type != InventoryType::Extensible || result == VerifyResult::Succeed {
            context.event_bus().publish_relay_outcome(outcome);
        }
    }
}
