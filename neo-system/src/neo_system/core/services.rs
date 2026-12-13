//! Service accessors, actor handles, shutdown, and builtin actor bootstrap.

use super::*;

impl NeoSystem {
    /// View of the underlying actor system.
    pub fn actor_system(&self) -> &ActorSystem {
        &self.actor_system
    }

    /// Accessor for broadcasting over the event stream.
    pub fn event_stream(&self) -> EventStreamHandle {
        self.actor_system.event_stream()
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

    /// Convenience wrapper returning `Duration` between blocks.
    pub fn time_per_block(&self) -> Duration {
        let settings = &self.settings;
        let store_cache = StoreCache::new_from_snapshot(self.store().snapshot());
        let index = LedgerContract::new()
            .current_index(&store_cache)
            .unwrap_or(0);

        if !settings.is_hardfork_enabled(Hardfork::HfEchidna, index) {
            return settings.time_per_block();
        }

        PolicyContract::get_milliseconds_per_block_snapshot(&store_cache).map_or_else(
            || settings.time_per_block(),
            |ms| Duration::from_millis(ms as u64),
        )
    }

    /// Returns the max valid-until-block increment with Policy overrides after HF_Echidna.
    pub fn max_valid_until_block_increment(&self) -> u32 {
        let settings = &self.settings;
        let store_cache = StoreCache::new_from_snapshot(self.store().snapshot());
        let index = LedgerContract::new()
            .current_index(&store_cache)
            .unwrap_or(0);

        if !settings.is_hardfork_enabled(Hardfork::HfEchidna, index) {
            return settings.max_valid_until_block_increment;
        }

        PolicyContract::new()
            .get_max_valid_until_block_increment_snapshot(&store_cache, settings)
            .unwrap_or(settings.max_valid_until_block_increment)
    }

    /// Returns the max traceable blocks with Policy overrides after HF_Echidna.
    pub fn max_traceable_blocks(&self) -> u32 {
        let settings = &self.settings;
        let store_cache = StoreCache::new_from_snapshot(self.store().snapshot());
        let index = LedgerContract::new()
            .current_index(&store_cache)
            .unwrap_or(0);

        if !settings.is_hardfork_enabled(Hardfork::HfEchidna, index) {
            return settings.max_traceable_blocks;
        }

        PolicyContract::get_max_traceable_blocks_snapshot(&store_cache)
            .unwrap_or(settings.max_traceable_blocks)
    }

    /// Reference to the blockchain actor.
    pub fn blockchain_actor(&self) -> ActorRef {
        self.blockchain.raw_ref().clone()
    }

    /// Typed command handle for the blockchain actor.
    pub fn blockchain_handle(&self) -> BlockchainHandle {
        self.blockchain.clone()
    }

    /// Reference to the local node actor.
    pub fn local_node_actor(&self) -> ActorRef {
        self.local_node.raw_ref().clone()
    }

    /// Typed command handle for the local node actor.
    pub fn local_node_handle(&self) -> LocalNodeHandle {
        self.local_node.clone()
    }

    /// Reference to the task manager actor.
    pub fn task_manager_actor(&self) -> ActorRef {
        self.task_manager.raw_ref().clone()
    }

    /// Typed command handle for the task manager actor.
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
    pub fn genesis_block(&self) -> Arc<neo_protocol::execution::Block> {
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

    /// Returns the state store service when available (None if not registered).
    pub fn state_store(&self) -> CoreResult<Option<Arc<dyn StateStore>>> {
        self.context.state_store()
    }

    /// Gracefully shuts down the actor hierarchy.
    pub async fn shutdown(self: Arc<Self>) -> CoreResult<()> {
        broadcast_plugin_event(&PluginEvent::NodeStopping);
        // Drop the global logging hook to avoid leaking callbacks across system lifetimes.
        ExtensionsUtility::set_logging(None);
        timeouts::log_stats();
        self.tx_router.abort();
        let result = self.actor_system.shutdown().await.map_err(to_core_error);
        self.context.local_node_state.clear_system_context();
        let context: Arc<dyn SystemContext> = self.context.clone();
        super::super::system_context::clear_system_context(&context);
        result
    }
}

pub(super) fn configure_logging_hook(context: &Arc<NeoSystemContext>) {
    let logging_context = Arc::downgrade(context);
    ExtensionsUtility::set_logging(Some(Box::new(move |source, level, message| {
        if let Some(ctx) = logging_context.upgrade() {
            let local_level: LogLevel = level;
            ctx.notify_logging_handlers(&source, local_level, &message);
        }
    })));
}

pub(super) fn register_builtin_services(
    service_registry: &Arc<ServiceRegistry>,
    local_node_state: &Arc<LocalNode>,
    ledger: &Arc<LedgerContext>,
    memory_pool: &Arc<Mutex<MemoryPool>>,
    state_store: &Arc<dyn StateStoreService>,
) -> CoreResult<()> {
    // Note: Cannot use Arc::clone() here because we need to coerce concrete Arc<T> to Arc<dyn Any>
    let local_node_any: Arc<dyn Any + Send + Sync> = local_node_state.clone();
    service_registry.register(local_node_any, Some("LocalNode".to_string()))?;

    let ledger_any: Arc<dyn Any + Send + Sync> = ledger.clone();
    service_registry.register(ledger_any, Some("Ledger".to_string()))?;

    let mem_pool_any: Arc<dyn Any + Send + Sync> = memory_pool.clone();
    service_registry.register(mem_pool_any, Some("MemoryPool".to_string()))?;

    // Register state_store as its concrete type via Any
    // Since state_store is Arc<dyn StateStoreService>, we need to box it
    let state_store_boxed: Arc<dyn Any + Send + Sync> = Arc::new(state_store.clone());
    service_registry.register(state_store_boxed, Some(STATE_STORE_SERVICE.to_string()))?;
    Ok(())
}

pub(super) fn register_builtin_services_without_state(
    service_registry: &Arc<ServiceRegistry>,
    local_node_state: &Arc<LocalNode>,
    ledger: &Arc<LedgerContext>,
    memory_pool: &Arc<Mutex<MemoryPool>>,
) -> CoreResult<()> {
    let local_node_any: Arc<dyn Any + Send + Sync> = local_node_state.clone();
    service_registry.register(local_node_any, Some("LocalNode".to_string()))?;

    let ledger_any: Arc<dyn Any + Send + Sync> = ledger.clone();
    service_registry.register(ledger_any, Some("Ledger".to_string()))?;

    let mem_pool_any: Arc<dyn Any + Send + Sync> = memory_pool.clone();
    service_registry.register(mem_pool_any, Some("MemoryPool".to_string()))?;
    Ok(())
}

pub(super) fn spawn_core_actors(
    actor_system: &ActorSystem,
    ledger: Arc<LedgerContext>,
    local_node_state: Arc<LocalNode>,
    settings: Arc<ProtocolSettings>,
) -> CoreResult<(
    BlockchainHandle,
    LocalNodeHandle,
    TaskManagerHandle,
    TransactionRouterHandle,
)> {
    let blockchain = actor_system
        .actor_of(Blockchain::props(ledger), "blockchain")
        .map_err(to_core_error)?;
    let blockchain = BlockchainHandle::new(blockchain);
    let local_node = actor_system
        .actor_of(LocalNode::props(local_node_state), "local_node")
        .map_err(to_core_error)?;
    let local_node = LocalNodeHandle::new(local_node);
    let task_manager = actor_system
        .actor_of(TaskManager::props(), "task_manager")
        .map_err(to_core_error)?;
    let task_manager = TaskManagerHandle::new(task_manager);
    let tx_router = TransactionRouterHandle::spawn(settings, blockchain.clone());
    Ok((blockchain, local_node, task_manager, tx_router))
}

pub(super) fn attach_system_to_actors(
    blockchain: &BlockchainHandle,
    local_node_state: &Arc<LocalNode>,
    task_manager: &TaskManagerHandle,
    context: Arc<NeoSystemContext>,
) -> CoreResult<()> {
    // System attachment travels as this crate's `BlockchainSystemCommand`
    // envelope (split from the neo-core-resident `BlockchainCommand`).
    blockchain
        .raw_ref()
        .tell(BlockchainSystemCommand::AttachSystem(context.clone()))
        .map_err(|e| CoreError::system(e.to_string()))?;
    local_node_state.set_system_context(context.clone());
    task_manager.attach_system(context).map_err(to_core_error)?;
    blockchain
        .tell(BlockchainCommand::Initialize)
        .map_err(|e| CoreError::system(e.clone()))?;
    Ok(())
}

// to_core_error has been extracted to super::helpers module
// TransactionRouterHandle has been extracted to super::actors module
