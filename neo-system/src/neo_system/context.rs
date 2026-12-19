//! Shared runtime context for `NeoSystem`.
//!
//! This module exposes handles to core actors, services, and caches that are
//! shared across the node. It encapsulates read-only accessors, event
//! registration, and data retrieval helpers while keeping the heavy orchestration
//! logic in `core.rs`.

use parking_lot::{Mutex, RwLock};
use std::any::Any;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use tracing::trace;

use super::actors::TransactionRouterHandle;
use super::event_bus::SystemEventBus;
use super::registry::ServiceRegistry;
use super::relay::RelayExtensibleCache;
use super::system::{ReadinessSource, ReadinessStatus};
use crate::blockchain::BlockchainHandle;
use crate::i_event_handlers::{CommittedHandler, CommittingHandler, WalletChangedHandler};
use crate::mempool::MemoryPool;
use crate::network::p2p::{
    LocalNode, LocalNodeHandle, P2PContext, TaskManagerHandle,
    payloads::{extensible_payload::ExtensiblePayload, header::Header, transaction::Transaction},
};
use crate::services::StateStoreService as StateStore;
use crate::services::SystemContext;
use crate::services::{MempoolService, PeerManagerService, StateStoreService};
use neo_execution::application_engine::ApplicationEngine;
use neo_execution::error::CoreResult;
use neo_execution::ledger::{
    HeaderCache, LedgerContext, PersistCompleted, PersistFailed, RelayReply,
};
use neo_execution::ledger_contract::LedgerContract;
use neo_primitives::LogEventArgs;
use neo_primitives::codec::HashSetCache;
use neo_primitives::contains_transaction_type::ContainsTransactionType;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_storage::persistence::data_cache::{DataCacheConfig, PrefetchConfig};
use neo_storage::persistence::{StoreCache, store::Store, store_provider::StoreProvider};
use neo_vm::NotifyEventArgs;
use neo_wallets::Wallet;

use super::core::NeoSystem;
use async_trait::async_trait;

mod events;
mod observation;
mod queries;

pub use observation::{
    TRANSACTION_EXECUTION_OBSERVATION_RULE_VERSION,
    TRANSACTION_EXECUTION_OBSERVATION_SCHEMA_VERSION, TransactionExecutionExceptionCategory,
    TransactionExecutionObservation, TransactionExecutionSink, TransactionExecutionStage,
};

/// Lightweight handle exposing shared system facilities to actors outside the core module.
pub struct NeoSystemContext {
    /// Typed broadcast event bus for this system instance.
    pub event_bus: SystemEventBus,
    /// Handle to the blockchain loop.
    pub blockchain: BlockchainHandle,
    /// Handle to the local node loop (peer supervisor).
    pub local_node: LocalNodeHandle,
    /// Handle to the task manager loop coordinating inventory download.
    pub task_manager: TaskManagerHandle,
    /// Handle to the transaction router worker.
    pub tx_router: TransactionRouterHandle,
    /// Global service registry mirrored from the C# implementation.
    pub(crate) service_registry: Arc<ServiceRegistry>,
    /// Registered callbacks for wallet changes.
    pub wallet_changed_handlers: Arc<RwLock<Vec<Arc<dyn WalletChangedHandler + Send + Sync>>>>,
    /// Currently active wallet, if any.
    pub current_wallet: Arc<RwLock<Option<Arc<dyn Wallet>>>>,
    /// Store provider used to instantiate persistence backends.
    pub store_provider: Arc<dyn StoreProvider>,
    /// Active persistence store.
    pub store: Arc<dyn Store>,
    /// Speculative prefetch configuration applied to caches opened over the
    /// store's latest state (disabled unless the owner opts in).
    pub(crate) store_prefetch: PrefetchConfig,
    /// Cached genesis block shared with the blockchain actor.
    pub(crate) genesis_block: Arc<neo_protocol::payloads::Block>,
    pub(crate) ledger: Arc<LedgerContext>,
    pub(crate) state_service_enabled: bool,
    pub(crate) state_store: Option<Arc<dyn StateStore>>,
    pub(crate) memory_pool: Arc<Mutex<MemoryPool>>,
    /// Hashes of transactions refused since the last block was persisted.
    pub(crate) recent_rejects: Mutex<HashSetCache<UInt256>>,
    pub(crate) header_cache: Arc<HeaderCache>,
    pub(crate) local_node_state: Arc<LocalNode>,
    pub(crate) settings: Arc<ProtocolSettings>,
    pub(crate) relay_cache: Arc<RelayExtensibleCache>,
    pub(crate) system: RwLock<Option<Weak<NeoSystem>>>,
    pub(crate) committing_handlers: Arc<RwLock<Vec<Arc<dyn CommittingHandler + Send + Sync>>>>,
    pub(crate) committed_handlers: Arc<RwLock<Vec<Arc<dyn CommittedHandler + Send + Sync>>>>,
    pub(crate) transaction_execution_sink: OnceLock<TransactionExecutionSink>,
    pub(crate) dropped_transaction_execution_observations: AtomicU64,
    /// Fast sync mode - disables expensive event publishing during initial sync
    pub(crate) fast_sync_mode: Arc<AtomicBool>,
}

/// How many refused transactions are kept. The oldest is dropped first, so a
/// flood of invalid transactions costs a bounded amount of memory.
pub(crate) const RECENT_REJECTS_CAPACITY: usize = 50_000;

impl fmt::Debug for NeoSystemContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NeoSystemContext")
            .field("event_bus", &"SystemEventBus")
            .field("blockchain", &self.blockchain)
            .field("local_node", &self.local_node)
            .field("task_manager", &self.task_manager)
            .field("tx_router", &self.tx_router)
            .field("services", &"ServiceRegistry")
            .field("store_provider", &"StoreProvider")
            .field("store", &"Store")
            .field("ledger_height", &self.ledger.current_height())
            .field("memory_pool_size", &self.memory_pool.lock().count())
            .field("recent_rejects", &self.recent_rejects.lock().count())
            .field("cached_headers", &self.header_cache.count())
            .finish()
    }
}

impl ReadinessSource for NeoSystemContext {
    fn readiness(&self, max_header_lag: Option<u32>) -> ReadinessStatus {
        NeoSystemContext::readiness(self, max_header_lag)
    }

    fn has_named_service(&self, name: &str) -> bool {
        NeoSystemContext::has_named_service(self, name)
    }

    fn rpc_service_name(&self) -> String {
        NeoSystemContext::rpc_service_name(self)
    }
}

impl NeoSystemContext {
    /// Retrieves a service by name using a typed handle backed by the registry.
    fn typed_service<T>(&self, name: &str) -> CoreResult<Option<Arc<T>>>
    where
        T: Any + Send + Sync + 'static,
    {
        if let Some(service) = self.service_registry.get_typed::<T>()? {
            return Ok(Some(service));
        }
        self.service_registry.get_named_service::<T>(name)
    }

    /// Opens a typed read/write cache directly over the store's latest state.
    pub fn store_cache(&self) -> StoreCache {
        let use_hot_key_cache = !self.store.is_in_memory() || self.store_prefetch.enabled;
        let use_read_cache = (!self.store.is_in_memory() && !self.store.is_memory_mapped())
            || self.store_prefetch.enabled;
        StoreCache::new_from_store_with_config(
            self.store.clone(),
            false,
            DataCacheConfig {
                enable_read_cache: use_read_cache,
                enable_hot_key_cache: use_hot_key_cache,
                prefetch: self.store_prefetch,
                ..DataCacheConfig::default()
            },
        )
    }

    /// Opens a typed read/write cache over a fresh store snapshot, isolating
    /// reads from concurrent writes until the snapshot is committed.
    ///
    /// A snapshot is immutable, so it has no bounded seek delegate and the
    /// prefetch configuration cannot cause speculative reads here; the setting
    /// is forwarded only so counters and configuration stay observable.
    pub fn store_snapshot_cache(&self) -> StoreCache {
        let snapshot = self.store.snapshot();
        let use_hot_key_cache = !self.store.is_in_memory() || self.store_prefetch.enabled;
        let use_read_cache = (!self.store.is_in_memory() && !self.store.is_memory_mapped())
            || self.store_prefetch.enabled;
        StoreCache::new_from_snapshot_with_config(
            snapshot,
            DataCacheConfig {
                enable_read_cache: use_read_cache,
                enable_hot_key_cache: use_hot_key_cache,
                prefetch: self.store_prefetch,
                ..DataCacheConfig::default()
            },
        )
    }

    /// Returns the canonical genesis block.
    pub fn genesis_block(&self) -> Arc<neo_protocol::payloads::Block> {
        self.genesis_block.clone()
    }

    /// Returns the RPC service name for the current network (if configured).
    pub fn rpc_service_name(&self) -> String {
        format!("RpcServer:{}", self.settings.network)
    }

    /// Access the registered RPC service for this network if present.
    pub fn rpc_service<T>(&self) -> CoreResult<Option<Arc<T>>>
    where
        T: Any + Send + Sync + 'static,
    {
        self.typed_service::<T>(&self.rpc_service_name())
    }

    /// Shared access to the ledger context.
    pub fn ledger(&self) -> Arc<LedgerContext> {
        self.ledger.clone()
    }

    /// Access the registered state store service if present.
    pub fn state_store(&self) -> CoreResult<Option<Arc<dyn StateStore>>> {
        if !self.state_service_enabled {
            return Ok(None);
        }
        Ok(self.state_store.clone())
    }

    /// Typed state store view.
    pub fn state_store_typed(&self) -> CoreResult<Option<Arc<dyn StateStoreService>>> {
        Ok(self
            .state_store()?
            .map(|svc| svc as Arc<dyn StateStoreService>))
    }

    /// Access the shared ledger context service if present.
    pub fn ledger_service(&self) -> CoreResult<Option<Arc<LedgerContext>>> {
        if let Some(service) = self.typed_service::<LedgerContext>("Ledger")? {
            return Ok(Some(service));
        }
        Ok(Some(self.ledger.clone()))
    }

    /// Typed ledger view - returns the shared `LedgerContext` when present.
    pub fn ledger_typed(&self) -> CoreResult<Option<Arc<LedgerContext>>> {
        self.ledger_service()
    }

    /// Access the shared memory pool service if present.
    pub fn mempool_service(&self) -> CoreResult<Option<Arc<Mutex<MemoryPool>>>> {
        if let Some(service) = self.typed_service::<Mutex<MemoryPool>>("MemoryPool")? {
            return Ok(Some(service));
        }
        Ok(Some(self.memory_pool.clone()))
    }

    /// Typed mempool service view for consumers that only need trait methods.
    pub fn mempool_typed(
        &self,
    ) -> CoreResult<Option<Arc<dyn MempoolService + Send + Sync + 'static>>> {
        Ok(self.mempool_service()?.map(|svc| {
            Arc::new(crate::mempool::services::MutexMempoolService::new(svc))
                as Arc<dyn MempoolService + Send + Sync>
        }))
    }

    /// Access the registered local node state service if present.
    pub fn local_node_service(&self) -> CoreResult<Option<Arc<LocalNode>>> {
        if let Some(service) = self.typed_service::<LocalNode>("LocalNode")? {
            return Ok(Some(service));
        }
        Ok(Some(self.local_node_state.clone()))
    }

    /// Check if fast sync mode is enabled (skips expensive event publishing).
    pub fn is_fast_sync_mode(&self) -> bool {
        self.fast_sync_mode.load(Ordering::Relaxed)
    }

    /// Enable fast sync mode for initial chain synchronization.
    pub fn enable_fast_sync_mode(&self) {
        self.fast_sync_mode.store(true, Ordering::Relaxed);
    }

    /// Disable fast sync mode (e.g., after initial sync complete).
    pub fn disable_fast_sync_mode(&self) {
        self.fast_sync_mode.store(false, Ordering::Relaxed);
    }

    /// Typed peer manager view.
    pub fn peer_manager_typed(&self) -> CoreResult<Option<Arc<dyn PeerManagerService>>> {
        Ok(self
            .local_node_service()?
            .map(|svc| svc as Arc<dyn PeerManagerService>))
    }

    /// Snapshot of basic readiness (ledger sync) using the provided lag threshold.
    pub fn readiness(&self, max_header_lag: Option<u32>) -> ReadinessStatus {
        self.neo_system()
            .map_or_else(ReadinessStatus::unhealthy, |sys| {
                sys.readiness(max_header_lag)
            })
    }

    /// Returns `true` when the node is considered ready (sync within the given lag).
    pub fn is_ready(&self, max_header_lag: Option<u32>) -> bool {
        self.readiness(max_header_lag).healthy
    }

    /// Provides access to the shared memory pool handle.
    pub fn memory_pool_handle(&self) -> Arc<Mutex<MemoryPool>> {
        self.memory_pool.clone()
    }

    /// Provides access to the shared header cache.
    pub fn header_cache(&self) -> Arc<HeaderCache> {
        self.header_cache.clone()
    }

    /// Returns a clone of the protocol settings.
    pub fn protocol_settings(&self) -> Arc<ProtocolSettings> {
        self.settings.clone()
    }

    /// Sets a weak reference to the owning NeoSystem.
    pub fn set_system(&self, system: Weak<NeoSystem>) {
        *self.system.write() = Some(system);
    }

    /// Attempts to upgrade to a strong reference to the NeoSystem.
    ///
    /// Returns `None` if:
    /// - The weak reference was never set
    /// - The NeoSystem has been dropped (shutdown in progress)
    ///
    /// Callers should handle `None` gracefully, typically by aborting the
    /// current operation or returning early.
    pub fn neo_system(&self) -> Option<Arc<NeoSystem>> {
        let result = self
            .system
            .read()
            .as_ref()
            .and_then(std::sync::Weak::upgrade);

        if result.is_none() {
            // Log at trace level to avoid spam during normal shutdown
            trace!(
                target: "neo",
                "NeoSystem weak reference upgrade failed - system may be shutting down or not yet initialized"
            );
        }

        result
    }

    /// Returns `true` if the NeoSystem is still alive and accessible.
    ///
    /// This is a lightweight check that doesn't acquire a strong reference.
    pub fn is_system_alive(&self) -> bool {
        self.system
            .read()
            .as_ref()
            .is_some_and(|weak| weak.strong_count() > 0)
    }
}

impl SystemContext for NeoSystemContext {
    fn store_cache(&self) -> StoreCache {
        NeoSystemContext::store_cache(self)
    }

    fn protocol_settings(&self) -> Arc<ProtocolSettings> {
        NeoSystemContext::protocol_settings(self)
    }

    fn current_block_index(&self) -> u32 {
        self.ledger.current_height()
    }

    fn block_hash_at(&self, index: u32) -> Option<UInt256> {
        NeoSystemContext::block_hash_at(self, index)
    }

    fn mempool_count(&self) -> usize {
        self.memory_pool.lock().count()
    }

    fn mempool_contains(&self, hash: &UInt256) -> bool {
        self.memory_pool.lock().contains_key(hash)
    }

    fn header_height(&self) -> u32 {
        self.ledger.highest_header_index()
    }

    fn is_ready(&self) -> bool {
        self.is_ready(Some(20))
    }

    fn notify_application_log(&self, engine: &ApplicationEngine, args: &LogEventArgs) {
        NeoSystemContext::notify_application_log(self, engine, args);
    }

    fn notify_application_notify(&self, engine: &ApplicationEngine, args: &NotifyEventArgs) {
        NeoSystemContext::notify_application_notify(self, engine, args);
    }
}

#[async_trait]
impl P2PContext for NeoSystemContext {
    fn subscribe_persist_completed(&self) -> tokio::sync::broadcast::Receiver<PersistCompleted> {
        self.event_bus.subscribe_persist_completed()
    }

    fn subscribe_persist_failed(&self) -> tokio::sync::broadcast::Receiver<PersistFailed> {
        self.event_bus.subscribe_persist_failed()
    }

    async fn submit_inventory_block(
        &self,
        block: Arc<neo_protocol::payloads::Block>,
        relay: bool,
        sender_id: Option<u64>,
        reply: Option<neo_p2p::p2p::ports::RelayReply>,
    ) -> Result<(), String> {
        self.blockchain
            .send(neo_execution::ledger::BlockchainCommand::InventoryBlock {
                block,
                relay,
                sender_id,
                reply: reply.map(convert_relay_reply),
            })
            .await
    }

    async fn submit_inventory_extensible(
        &self,
        payload: ExtensiblePayload,
        relay: bool,
        reply: Option<neo_p2p::p2p::ports::RelayReply>,
    ) -> Result<(), String> {
        self.blockchain
            .send(neo_execution::ledger::BlockchainCommand::InventoryExtensible {
                payload,
                relay,
                reply: reply.map(convert_relay_reply),
            })
            .await
    }

    async fn submit_headers(&self, headers: Vec<Header>) -> Result<(), String> {
        self.blockchain
            .send(neo_execution::ledger::BlockchainCommand::Headers(
                headers
                    .into_iter()
                    .map(|h| Arc::new(neo_protocol::payloads::Block::from_parts(h, Vec::new())))
                    .collect(),
            ))
            .await
    }

    fn task_manager(&self) -> TaskManagerHandle {
        self.task_manager.clone()
    }

    fn mempool_capacity(&self) -> usize {
        self.memory_pool.lock().capacity
    }

    fn is_fast_sync_mode(&self) -> bool {
        NeoSystemContext::is_fast_sync_mode(self)
    }

    fn current_block_index(&self) -> u32 {
        NeoSystemContext::current_block_index(self)
    }

    fn highest_header_index(&self) -> u32 {
        self.ledger.highest_header_index()
    }

    fn header_tip_index(&self) -> Option<u32> {
        self.header_cache.last().map(|header| header.index())
    }

    fn contains_block(&self, hash: &UInt256) -> bool {
        LedgerContract::new().contains_block(&self.store_cache(), hash)
    }

    fn contains_ledger_transaction(&self, hash: &UInt256) -> bool {
        match LedgerContract::new().contains_transaction(&self.store_cache(), hash) {
            Ok(contains) => contains,
            Err(error) => {
                // Absent answers keep the request alive: the peer is asked for
                // a payload whose local state could not be read, which is the
                // safe direction for a sync request.
                tracing::warn!(
                    target: "neo",
                    error = %error,
                    "ledger contains_transaction failed; treating as not persisted"
                );
                false
            }
        }
    }

    fn try_get_block(&self, hash: &UInt256) -> Option<neo_execution::ledger::Block> {
        NeoSystemContext::try_get_block(self, hash)
    }

    fn try_get_extensible(&self, hash: &UInt256) -> Option<ExtensiblePayload> {
        NeoSystemContext::try_get_extensible(self, hash)
    }

    fn try_get_relay_extensible(&self, hash: &UInt256) -> Option<ExtensiblePayload> {
        NeoSystemContext::try_get_relay_extensible(self, hash)
    }

    fn block_hashes_from(&self, hash_start: &UInt256, count: usize) -> Vec<UInt256> {
        NeoSystemContext::block_hashes_from(self, hash_start, count)
    }

    fn block_hash_at(&self, index: u32) -> Option<UInt256> {
        NeoSystemContext::block_hash_at(self, index)
    }

    fn headers_from_index(&self, index_start: u32, count: usize) -> Vec<Header> {
        NeoSystemContext::headers_from_index(self, index_start, count)
    }

    fn try_get_transaction_from_mempool(&self, hash: &UInt256) -> Option<Transaction> {
        NeoSystemContext::try_get_transaction_from_mempool(self, hash)
    }

    fn contains_transaction(&self, hash: &UInt256) -> ContainsTransactionType {
        NeoSystemContext::contains_transaction(self, hash)
    }

    fn contains_conflict_hash(&self, hash: &UInt256, signers: &[UInt160]) -> bool {
        NeoSystemContext::contains_conflict_hash(self, hash, signers)
    }

    fn is_recently_rejected(&self, hash: &UInt256) -> bool {
        NeoSystemContext::is_recently_rejected(self, hash)
    }

    fn mempool_transaction_hashes(&self) -> Vec<UInt256> {
        NeoSystemContext::mempool_transaction_hashes(self)
    }

    async fn enqueue_preverify(
        &self,
        transaction: Transaction,
        relay: bool,
        reply: Option<neo_p2p::p2p::ports::RelayReply>,
    ) -> Result<(), String> {
        self.tx_router
            .enqueue_preverify_from(transaction, relay, reply.map(convert_relay_reply))
            .await
    }
}

fn convert_relay_reply(reply: neo_p2p::p2p::ports::RelayReply) -> RelayReply {
    match reply {
        neo_p2p::p2p::ports::RelayReply::Channel(tx) => RelayReply::Channel(tx),
        neo_p2p::p2p::ports::RelayReply::Oneshot(tx) => RelayReply::Oneshot(tx),
    }
}

#[cfg(test)]
mod tests {
    use super::queries::is_judgement;
    use neo_primitives::VerifyResult;

    #[test]
    fn only_the_pools_own_answers_and_this_nodes_condition_are_not_judgements() {
        for result in [
            VerifyResult::Succeed,
            VerifyResult::AlreadyInPool,
            VerifyResult::UnableToVerify,
            VerifyResult::LocalFailure,
            VerifyResult::Unknown,
        ] {
            assert!(!is_judgement(result), "{result:?}");
        }

        let judgements = (0..=16u8)
            .filter_map(VerifyResult::from_byte)
            .filter(|result| is_judgement(*result))
            .count();
        assert_eq!(judgements, 12);
    }
}
