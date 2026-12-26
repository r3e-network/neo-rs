//! Service accessors, actor handles, shutdown, and builtin actor bootstrap.

use super::*;

// Runtime accessors keep their activation check and read only the requested setting.
struct PolicyView<'a> {
    settings: &'a ProtocolSettings,
    overrides: Option<&'a StoreCache>,
}

impl PolicyView<'_> {
    fn time_per_block(&self) -> Duration {
        self.overrides
            .and_then(PolicyContract::get_milliseconds_per_block_snapshot)
            .map_or_else(
                || self.settings.time_per_block(),
                |ms| Duration::from_millis(u64::from(ms)),
            )
    }

    fn max_valid_until_block_increment(&self) -> u32 {
        self.overrides
            .and_then(|cache| {
                PolicyContract::new()
                    .get_max_valid_until_block_increment_snapshot(cache, self.settings)
                    .ok()
            })
            .unwrap_or(self.settings.max_valid_until_block_increment)
    }

    fn max_traceable_blocks(&self) -> u32 {
        self.overrides
            .and_then(PolicyContract::get_max_traceable_blocks_snapshot)
            .unwrap_or(self.settings.max_traceable_blocks)
    }
}

impl NeoSystem {
    /// Accessor for the typed broadcast event bus.
    pub fn event_bus(&self) -> &SystemEventBus {
        &self.event_bus
    }

    /// Returns a cloneable context handle with references to core actors and services.
    pub fn context(&self) -> Arc<NeoSystemContext> {
        self.context.clone()
    }

    /// Runtime configuration reference.
    pub fn settings(&self) -> &ProtocolSettings {
        &self.settings
    }

    /// Shared handle to the runtime configuration.
    pub fn settings_arc(&self) -> Arc<ProtocolSettings> {
        self.context.settings()
    }

    /// Returns the state-root commit handler when state tracking is enabled.
    /// The same instance is registered in the block persistence pipeline and
    /// has recovered its persisted MPT baseline before this system is returned.
    pub fn state_commit_handlers(
        &self,
    ) -> Option<Arc<crate::state_service::StateServiceCommitHandlers>> {
        self.state_commit_handlers.clone()
    }

    /// Typed ledger view.
    pub fn ledger_typed(&self) -> CoreResult<Option<Arc<LedgerContext>>> {
        self.context.ledger_typed()
    }

    /// Typed mempool view.
    pub fn mempool_typed(&self) -> CoreResult<Option<Arc<dyn MempoolService + Send + Sync>>> {
        self.context.mempool_typed()
    }

    /// Typed peer manager view.
    pub fn peer_manager_typed(&self) -> CoreResult<Option<Arc<dyn PeerManagerService>>> {
        self.context.peer_manager_typed()
    }

    /// Typed state store view.
    pub fn state_store_typed(&self) -> CoreResult<Option<Arc<dyn StateStoreService>>> {
        self.context.state_store_typed()
    }

    fn policy_view<'a>(&'a self, cache: &'a StoreCache) -> CoreResult<PolicyView<'a>> {
        let index = LedgerContract::new().current_index(cache)?;
        let active = self
            .settings
            .is_hardfork_enabled(Hardfork::HfEchidna, index);
        Ok(PolicyView {
            settings: &self.settings,
            overrides: active.then_some(cache),
        })
    }

    /// Pins a short-lived, fallible store view for related RPC reads. A
    /// private hot-key cache has no reuse across requests and sharing the live
    /// cache here could mix entries from another commit with this snapshot.
    pub fn try_read_snapshot(&self) -> CoreResult<StoreCache> {
        let snapshot = self.store().try_snapshot()?;
        Ok(StoreCache::new_from_snapshot_with_config(
            snapshot,
            DataCacheConfig {
                enable_hot_key_cache: false,
                track_reads_in_write_cache: false,
                ..DataCacheConfig::default()
            },
        ))
    }

    /// Reads the block interval, maximum traceable blocks and valid-until
    /// increment for one RPC version response, using one fallible snapshot.
    pub fn version_parameters(&self) -> CoreResult<(Duration, u32, u32)> {
        let snapshot = self.store().try_snapshot()?;
        let (ms, traceable, valid_until) =
            PolicyContract::rpc_version_parameters_snapshot(snapshot.as_ref(), &self.settings)?;
        Ok((Duration::from_millis(u64::from(ms)), traceable, valid_until))
    }

    /// Convenience wrapper returning `Duration` between blocks.
    ///
    /// A missing or corrupt current-block pointer fails closed instead of
    /// treating the tip as height `0` and flipping the Echidna fee/time gate.
    pub fn time_per_block(&self) -> CoreResult<Duration> {
        let store_cache = StoreCache::new_from_snapshot(self.store().snapshot());
        Ok(self.policy_view(&store_cache)?.time_per_block())
    }

    /// Returns the max valid-until-block increment with Policy overrides after HF_Echidna.
    ///
    /// A missing or corrupt current-block pointer fails closed instead of
    /// treating the tip as height `0`.
    pub fn max_valid_until_block_increment(&self) -> CoreResult<u32> {
        let store_cache = StoreCache::new_from_snapshot(self.store().snapshot());
        Ok(self
            .policy_view(&store_cache)?
            .max_valid_until_block_increment())
    }

    /// Returns the max traceable blocks with Policy overrides after HF_Echidna.
    ///
    /// A missing or corrupt current-block pointer fails closed instead of
    /// treating the tip as height `0`.
    pub fn max_traceable_blocks(&self) -> CoreResult<u32> {
        let store_cache = StoreCache::new_from_snapshot(self.store().snapshot());
        Ok(self.policy_view(&store_cache)?.max_traceable_blocks())
    }

    /// Typed command handle for the blockchain loop.
    pub fn blockchain_handle(&self) -> BlockchainHandle {
        self.blockchain.clone()
    }

    /// Typed command handle for the local node loop.
    pub fn local_node_handle(&self) -> LocalNodeHandle {
        self.local_node.clone()
    }

    /// Typed command handle for the task manager loop.
    pub fn task_manager_handle(&self) -> TaskManagerHandle {
        self.task_manager.clone()
    }

    /// Handle to the transaction router worker.
    pub fn tx_router_actor(&self) -> TransactionRouterHandle {
        self.tx_router.clone()
    }

    /// Shared in-memory ledger facade used by networking components.
    pub fn ledger_context(&self) -> Arc<LedgerContext> {
        self.ledger.clone()
    }

    /// Returns the canonical genesis block for this system instance.
    pub fn genesis_block(&self) -> Arc<neo_protocol::payloads::Block> {
        self.genesis_block.clone()
    }

    /// Returns the block hash at the given index if available.
    pub fn block_hash_at(&self, index: u32) -> Option<UInt256> {
        self.ledger.block_hash_at(index)
    }

    /// Returns the configured store provider.
    pub fn store_provider(&self) -> Arc<dyn StoreProvider> {
        self.store_provider.clone()
    }

    /// Returns the primary store instance.
    pub fn store(&self) -> Arc<dyn Store> {
        self.store.clone()
    }

    /// Borrows the primary store without bumping its `Arc` reference count.
    #[inline]
    pub fn store_ref(&self) -> &Arc<dyn Store> {
        &self.store
    }

    /// Returns the state store service when available (None if not registered).
    pub fn state_store(&self) -> CoreResult<Option<Arc<dyn StateStore>>> {
        self.context.state_store()
    }

    /// Lock-free, zero-allocation check for whether the state store service is enabled.
    #[inline]
    pub fn has_state_store(&self) -> bool {
        self.context.has_state_store()
    }

    /// Gracefully shuts down the actor hierarchy and drains any pending async Stage-B MPT work.
    pub async fn shutdown(self: Arc<Self>) -> CoreResult<()> {
        tracing::debug!(target: "neo::events", "node stopping");
        timeouts::log_stats();
        self.tx_router.abort();
        self.shutdown_token.cancel();
        let tasks = std::mem::take(&mut *self.core_tasks.lock());
        for task in tasks {
            if let Err(err) = task.await {
                tracing::warn!(target: "neo", error = %err, "core task join failed during shutdown");
            }
        }
        let result: CoreResult<()> = Ok(());
        // Drain Stage-B AFTER actors stop so no block can commit between the
        // watermark read, the MPT wait, and the caller's final durable flush.
        if self.state_commit_handlers().is_some() {
            let drain_sys = Arc::clone(&self);
            let final_tip = drain_sys.current_block_index();
            let drain_res = tokio::task::spawn_blocking(move || {
                drain_sys
                    .wait_until_state_root_height(final_tip, std::time::Duration::from_secs(30))
            })
            .await;
            match drain_res {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    tracing::warn!(
                        target: "neo",
                        ledger_tip = final_tip,
                        error = %err,
                        "async Stage-B MPT pipeline did not catch up during shutdown (0xf5 journal will replay on restart)"
                    );
                }
                Err(join_err) => {
                    tracing::warn!(
                        target: "neo",
                        ledger_tip = final_tip,
                        error = %join_err,
                        "async Stage-B MPT drain task failed during shutdown"
                    );
                }
            }
        }
        self.context.local_node_state.clear_system_context();
        result
    }
}

pub(super) fn spawn_core_tasks(
    shutdown: &CancellationToken,
    ledger: Arc<LedgerContext>,
    local_node_state: Arc<LocalNode>,
    settings: Arc<ProtocolSettings>,
) -> (
    BlockchainHandle,
    Arc<std::sync::OnceLock<Arc<NeoSystemContext>>>,
    LocalNodeHandle,
    TaskManagerHandle,
    TransactionRouterHandle,
    Vec<JoinHandle<()>>,
) {
    let (blockchain, blockchain_ctx, blockchain_task) =
        Blockchain::spawn(ledger, shutdown.child_token());
    let (local_node, local_node_task) =
        LocalNodeActor::spawn(local_node_state, shutdown.child_token());
    let (task_manager, task_manager_task) = TaskManager::spawn(shutdown.child_token());
    let tx_router = TransactionRouterHandle::spawn(settings, blockchain.clone());
    (
        blockchain,
        blockchain_ctx,
        local_node,
        task_manager,
        tx_router,
        vec![blockchain_task, local_node_task, task_manager_task],
    )
}

pub(super) fn attach_system_to_actors(
    blockchain: &BlockchainHandle,
    blockchain_ctx: &Arc<std::sync::OnceLock<Arc<NeoSystemContext>>>,
    local_node_state: &Arc<LocalNode>,
    task_manager: &TaskManagerHandle,
    context: Arc<NeoSystemContext>,
) -> CoreResult<()> {
    let _ = blockchain_ctx.set(context.clone());
    local_node_state.set_system_context(context.clone());
    task_manager.attach_system(context).map_err(to_core_error)?;
    blockchain
        .try_send(BlockchainCommand::Initialize)
        .map_err(to_core_error)?;
    Ok(())
}

// to_core_error has been extracted to super::helpers module
// TransactionRouterHandle has been extracted to super::actors module
