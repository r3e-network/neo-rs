//! Shared runtime context for `NeoSystem`.
//!
//! This module exposes handles to core actors, services, and caches that are
//! shared across the node. It encapsulates read-only accessors, event
//! registration, and data retrieval helpers while keeping the heavy orchestration
//! logic in `core.rs`.

use parking_lot::{Mutex, RwLock};
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use tracing::trace;

use super::actors::TransactionRouterHandle;
use super::event_bus::SystemEventBus;
use super::relay::RelayExtensibleCache;
use super::system::ReadinessStatus;
use crate::blockchain::BlockchainHandle;
use crate::events::handlers::{CommittedHandler, CommittingHandler, WalletChangedHandler};
use crate::mempool::MemoryPool;
use crate::services::StateStoreService as StateStore;
use crate::services::SystemContext;
use crate::services::{MempoolService, PeerManagerService, StateStoreService};
use neo_execution::LogEventArgs;
use neo_execution::application_engine::ApplicationEngine;
use neo_execution::error::CoreResult;
use neo_execution::ledger::{
    HeaderCache, LedgerContext, PersistCompleted, PersistFailed, RelayReply,
};
use neo_execution::ledger_contract::LedgerContract;
use neo_p2p::p2p::{
    LocalNode, LocalNodeHandle, P2PContext, TaskManagerHandle,
    payloads::{extensible_payload::ExtensiblePayload, header::Header, transaction::Transaction},
};
use neo_primitives::codec::HashSetCache;
use neo_primitives::contains_transaction_type::ContainsTransactionType;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_storage::persistence::data_cache::DataCacheConfig;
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
    /// Optional higher-layer extension services indexed by concrete `TypeId`.
    pub(crate) extensions: RwLock<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
    /// Registered callbacks for wallet changes.
    pub wallet_changed_handlers: Arc<RwLock<Vec<Arc<dyn WalletChangedHandler + Send + Sync>>>>,
    /// Currently active wallet, if any.
    pub current_wallet: Arc<RwLock<Option<Arc<dyn Wallet>>>>,
    /// Store provider used to instantiate persistence backends.
    pub store_provider: Arc<dyn StoreProvider>,
    /// Active persistence store.
    pub store: Arc<dyn Store>,
    /// Cached genesis block shared with the blockchain actor.
    pub(crate) genesis_block: Arc<neo_protocol::payloads::Block>,
    pub(crate) ledger: Arc<LedgerContext>,
    pub(crate) state_service_enabled: bool,
    pub(crate) state_store: Option<Arc<dyn StateStore>>,
    pub(crate) memory_pool: Arc<Mutex<MemoryPool>>,
    /// Hashes of transactions refused since the last block was persisted.
    pub(crate) recent_rejects: Mutex<HashSetCache<UInt256>>,
    /// Locally submitted (`sendrawtransaction`) transaction hashes mapped to
    /// their `valid_until_block` height for optional periodic rebroadcasting.
    pub(crate) tracked_local_txs: Mutex<HashMap<UInt256, u32>>,
    /// In-memory page boundary (hash, expiry) independent of the saved local markers.
    pub(crate) local_tx_rebroadcast_after: Mutex<Option<(UInt256, u32)>>,
    /// Pre-consensus multi-dimensional anomalous transaction firewall.
    pub(crate) tx_firewall: Arc<crate::mempool::TxAnomalyFirewall>,
    /// Monotonic count of rejected mempool admissions.
    pub(crate) admission_failures_total: AtomicU64,
    /// Monotonic count of custom-contract witness timeouts.
    pub(crate) witness_timeouts_total: AtomicU64,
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
    /// Shared generation-scoped hot-key cache reused across `store_cache()` calls.
    pub(crate) shared_hot_key_cache: Option<Arc<neo_storage::persistence::HotKeyCache>>,
}

/// How many refused transactions are kept. The oldest is dropped first, so a
/// flood of invalid transactions costs a bounded amount of memory.
pub(crate) const RECENT_REJECTS_CAPACITY: usize = 50_000;

/// Maximum locally submitted transaction hashes tracked for rebroadcasting.
pub(crate) const MAX_TRACKED_LOCAL_TXS: usize = 10_000;

impl fmt::Debug for NeoSystemContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NeoSystemContext")
            .field("event_bus", &"SystemEventBus")
            .field("blockchain", &self.blockchain)
            .field("local_node", &self.local_node)
            .field("task_manager", &self.task_manager)
            .field("tx_router", &self.tx_router)
            .field("services", &self.extensions.try_read().map(|m| m.len()))
            .field("store_provider", &"StoreProvider")
            .field("store", &"Store")
            .field("ledger_height", &self.ledger.current_height())
            .field("memory_pool_size", &self.memory_pool.lock().count())
            .field("recent_rejects", &self.recent_rejects.lock().count())
            .field("cached_headers", &self.header_cache.count())
            .finish()
    }
}

impl NeoSystemContext {
    /// Opens a typed read/write cache directly over the store's latest state.
    pub fn store_cache(&self) -> StoreCache {
        if let Some(ref shared) = self.shared_hot_key_cache {
            return StoreCache::new_from_store_with_shared_hot_key_cache(
                self.store.clone(),
                false,
                DataCacheConfig {
                    enable_hot_key_cache: true,
                    ..DataCacheConfig::default()
                },
                Arc::clone(shared),
            );
        }
        StoreCache::new_from_store_with_config(
            self.store.clone(),
            false,
            DataCacheConfig {
                enable_hot_key_cache: false,
                ..DataCacheConfig::default()
            },
        )
    }

    /// Opens a typed read/write cache over a fresh store snapshot, isolating
    /// reads from concurrent writes until the snapshot is committed.
    pub fn store_snapshot_cache(&self) -> StoreCache {
        let snapshot = self.store.snapshot();
        let use_hot_key_cache = !self.store.is_in_memory();
        StoreCache::new_from_snapshot_with_config(
            snapshot,
            DataCacheConfig {
                enable_hot_key_cache: use_hot_key_cache,
                ..DataCacheConfig::default()
            },
        )
    }

    /// Opens a lightweight read-only snapshot cache for short-lived verification
    /// and query paths (skips hot-key cache allocation and write-cache read mirroring).
    pub fn read_snapshot_cache(&self) -> StoreCache {
        Self::verification_view(self.store.snapshot())
    }

    /// Pin one verification view without panicking when all readers are busy.
    pub fn try_read_snapshot_cache(&self) -> CoreResult<StoreCache> {
        Ok(Self::verification_view(self.store.try_snapshot()?))
    }

    fn verification_view(snapshot: Arc<dyn neo_storage::persistence::StoreSnapshot>) -> StoreCache {
        StoreCache::new_from_snapshot_with_config(
            snapshot,
            DataCacheConfig {
                enable_hot_key_cache: false,
                track_reads_in_write_cache: false,
                ..DataCacheConfig::default()
            },
        )
    }

    /// Returns the canonical genesis block.
    pub fn genesis_block(&self) -> Arc<neo_protocol::payloads::Block> {
        self.genesis_block.clone()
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

    /// Lock-free, zero-allocation check for whether a state store service is enabled.
    #[inline]
    pub fn has_state_store(&self) -> bool {
        self.state_service_enabled && self.state_store.is_some()
    }

    /// Typed state store view.
    pub fn state_store_typed(&self) -> CoreResult<Option<Arc<dyn StateStoreService>>> {
        Ok(self
            .state_store()?
            .map(|svc| svc as Arc<dyn StateStoreService>))
    }

    /// Access the shared ledger context service if present.
    pub fn ledger_service(&self) -> CoreResult<Option<Arc<LedgerContext>>> {
        Ok(Some(self.ledger.clone()))
    }

    /// Typed ledger view - returns the shared `LedgerContext` when present.
    pub fn ledger_typed(&self) -> CoreResult<Option<Arc<LedgerContext>>> {
        Ok(Some(self.ledger.clone()))
    }

    /// Access the shared memory pool service if present.
    pub fn mempool_service(&self) -> CoreResult<Option<Arc<Mutex<MemoryPool>>>> {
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
        Ok(Some(self.local_node_state.clone()))
    }

    /// Access the pre-consensus multi-dimensional anomalous transaction firewall.
    #[must_use]
    pub fn tx_firewall(&self) -> &Arc<crate::mempool::TxAnomalyFirewall> {
        &self.tx_firewall
    }

    /// Monotonic count of rejected mempool admissions.
    #[must_use]
    pub fn admission_failures_total(&self) -> u64 {
        self.admission_failures_total.load(Ordering::Relaxed)
    }

    /// Monotonic count of witness timeouts observed during mempool admission.
    #[must_use]
    pub fn witness_timeouts_total(&self) -> u64 {
        self.witness_timeouts_total.load(Ordering::Relaxed)
    }

    /// Check if fast sync mode is enabled (skips expensive event publishing).
    pub fn is_fast_sync_mode(&self) -> bool {
        self.fast_sync_mode.load(Ordering::Relaxed)
    }

    /// Returns true when header tip leads persisted height by more than 64 blocks.
    #[must_use]
    pub fn is_deep_catchup(&self) -> bool {
        const CATCHUP_TX_DROP_THRESHOLD: u32 = 64;
        self.observed_header_height()
            .saturating_sub(self.current_block_index())
            > CATCHUP_TX_DROP_THRESHOLD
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

    /// Highest header accepted locally, including headers whose block bodies
    /// have not arrived yet. A retained historical header must not hide a
    /// more recent committed tip.
    #[must_use]
    pub fn observed_header_height(&self) -> u32 {
        self.header_cache
            .last_index()
            .unwrap_or_default()
            .max(self.ledger.highest_header_index())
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
        self.observed_header_height()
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
            .send(
                neo_execution::ledger::BlockchainCommand::InventoryExtensible {
                    payload,
                    relay,
                    reply: reply.map(convert_relay_reply),
                },
            )
            .await
    }

    async fn submit_headers(
        &self,
        headers: Vec<Header>,
        peer: Option<neo_p2p::p2p::PeerRef>,
    ) -> Result<(), String> {
        let on_done = peer.map(|peer| {
            let task_manager = self.task_manager.clone();
            neo_execution::ledger::HeadersDone::new(move || {
                if let Err(err) = task_manager.headers(peer) {
                    tracing::warn!(
                        target: "neo",
                        error = %err,
                        "failed to notify task manager about headers"
                    );
                }
            })
        });
        self.blockchain
            .send(neo_execution::ledger::BlockchainCommand::Headers {
                headers: headers
                    .into_iter()
                    .map(|h| Arc::new(neo_protocol::payloads::Block::from_parts(h, Vec::new())))
                    .collect(),
                on_done,
            })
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
        self.header_cache.last_index()
    }

    fn can_accept_header_batch(&self) -> bool {
        neo_execution::ledger::MAX_HEADERS.saturating_sub(self.header_cache.count()) >= 2_000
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

    fn is_transaction_hash_blacklisted(&self, hash: &UInt256) -> bool {
        self.tx_firewall
            .is_tx_hash_blacklisted(hash, neo_primitives::time_provider::unix_millis())
    }

    fn is_deep_catchup(&self) -> bool {
        NeoSystemContext::is_deep_catchup(self)
    }

    fn precheck_transaction_ingress(
        &self,
        tx: &Transaction,
    ) -> Option<neo_primitives::VerifyResult> {
        if self.is_deep_catchup() {
            return Some(neo_primitives::VerifyResult::UnableToVerify);
        }
        let now_ms = neo_primitives::time_provider::unix_millis();
        if let Some(matched) = self.tx_firewall.check_transaction(tx, now_ms) {
            self.admission_failures_total
                .fetch_add(1, Ordering::Relaxed);
            return Some(matched.admission_result());
        }
        if tx.valid_until_block() <= self.current_block_index() {
            return Some(neo_primitives::VerifyResult::Expired);
        }
        None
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
    fn mutable_local_policy_and_transient_outcomes_are_not_tip_scoped_judgements() {
        for result in [
            VerifyResult::Succeed,
            VerifyResult::AlreadyInPool,
            VerifyResult::PolicyFail,
            VerifyResult::UnableToVerify,
            VerifyResult::LocalFailure,
            VerifyResult::Unknown,
            VerifyResult::InvalidSignature,
            VerifyResult::Invalid,
            VerifyResult::OverSize,
            VerifyResult::InsufficientFunds,
            VerifyResult::HasConflicts,
            VerifyResult::OutOfMemory,
        ] {
            assert!(!is_judgement(result), "{result:?}");
        }

        let judgements = (0..=16u8)
            .filter_map(VerifyResult::from_byte)
            .filter(|result| is_judgement(*result))
            .count();
        assert_eq!(judgements, 5);
    }

    #[tokio::test]
    async fn test_witness_malleable_reject_not_cached() {
        let settings = neo_protocol::ProtocolSettings::testnet();
        let system = crate::NeoSystem::new(settings, None, None).expect("system");
        let ctx = system.context();
        let mut tx = neo_protocol::payloads::Transaction::new();
        tx.set_script(vec![0x40]);
        tx.add_signer(neo_protocol::payloads::Signer::new(
            neo_primitives::UInt160::from([1u8; 20]),
            neo_primitives::WitnessScope::CALLED_BY_ENTRY,
        ));
        let h = tx.hash();
        for res in [
            VerifyResult::InvalidSignature,
            VerifyResult::Invalid,
            VerifyResult::OverSize,
            VerifyResult::InsufficientFunds,
            VerifyResult::HasConflicts,
            VerifyResult::OutOfMemory,
        ] {
            ctx.remember_rejection_for_tx(&tx, h, res);
            assert!(!ctx.is_recently_rejected(&h), "{res:?} must not be cached");
        }
        // Unsigned structural defect (empty signers) is still cached.
        let mut empty_signers = tx;
        empty_signers.set_signers(Vec::new());
        let h2 = empty_signers.hash();
        ctx.remember_rejection_for_tx(&empty_signers, h2, VerifyResult::Invalid);
        assert!(ctx.is_recently_rejected(&h2));
    }
}
