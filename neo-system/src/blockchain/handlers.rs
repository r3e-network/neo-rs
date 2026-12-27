//
// handlers.rs - Message handlers for Blockchain actor
//

use super::*;

mod import;
mod inventory;
mod mempool;
mod persistence;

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

    /// Hydration retains historical headers through the persisted tip. Only
    /// a lead over that tip is a backlog, even before the next peer connects.
    fn header_lead(&self, context: &NeoSystemContext) -> u32 {
        context
            .header_cache()
            .last_index()
            .unwrap_or(0)
            .max(self.ledger.highest_header_index())
            .saturating_sub(context.ledger().current_height())
    }

    fn has_header_backlog(&self, context: &NeoSystemContext) -> bool {
        self.header_lead(context) > 0
    }

    /// Returns `true` when header tip leads persisted height by more than 64 blocks
    /// (deep catch-up), so remote relayed transactions would expire before sync finishes.
    pub(in crate::blockchain) fn is_deep_catchup(&self, context: &NeoSystemContext) -> bool {
        const CATCHUP_TX_DROP_THRESHOLD: u32 = 64;
        self.header_lead(context) > CATCHUP_TX_DROP_THRESHOLD
    }

    pub(super) fn handle_idle(&self, self_tx: &mpsc::Sender<BlockchainCommand>) {
        if let Some(system_context) = &self.system_context {
            if self.has_header_backlog(system_context) {
                return;
            }
            let Ok(store_cache) = system_context.try_read_snapshot_cache() else {
                // Let the actor's drain timer retry instead of spinning on Idle.
                return;
            };
            let settings = system_context.settings();
            let snapshot = store_cache.data_cache();
            let more_pending = system_context
                .memory_pool()
                .lock()
                .reverify_top_unverified_transactions(
                    MAX_TX_TO_REVERIFY_PER_IDLE,
                    snapshot,
                    &settings,
                    false,
                );

            if more_pending && let Err(error) = self_tx.try_send(BlockchainCommand::Idle) {
                tracing::debug!(
                    target: "neo",
                    %error,
                    "failed to enqueue idle reverify continuation"
                );
            }
        }
    }

    pub(super) fn initialize(&self) {
        let Some(context) = &self.system_context else {
            tracing::debug!(target: "neo", "blockchain initialize requested before context attached");
            return;
        };

        // Repairs write into the writer snapshot owned by this cache, so the
        // binding must stay mutable: staging alone leaves the store untouched.
        let mut store_cache = context.store_cache();
        let ledger_contract = LedgerContract::new();
        let Ok(persisted_index) = ledger_contract.current_index(&store_cache) else {
            tracing::warn!(
                target: "neo",
                "ledger current-block pointer unreadable during blockchain initialize; skipping tip repair"
            );
            return;
        };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn persisted_header_window_does_not_block_mempool_reverification() {
        let system = crate::NeoSystem::new(ProtocolSettings::default(), None, None).unwrap();
        let context = system.context();
        let actor = Blockchain::new(system.ledger_context());
        // Startup hydrates already persisted headers, including the tip.
        let tip = context.ledger().current_height();
        for lead in [0, 1, 64, 65] {
            let mut header = Header::new();
            header.set_index(tip + lead);
            context.header_cache().reset_to_tip(Some(header));
            assert_eq!(actor.has_header_backlog(&context), lead > 0);
            assert_eq!(actor.is_deep_catchup(&context), lead > 64);
        }
    }
}
