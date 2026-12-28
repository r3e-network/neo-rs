//! Core node system orchestration (actors, services, plugins, wallets, networking).
//!
//! This module contains the main `NeoSystem` and `NeoSystemContext` types that form
//! the heart of the Neo N3 blockchain node implementation.
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────┐
//! │                       NeoSystem                              │
//! │  ┌─────────────────────────────────────────────────────────┐│
//! │  │                  NeoSystemContext                        ││
//! │  │  ┌──────────┐ ┌──────────┐ ┌──────────┐ ┌─────────────┐ ││
//! │  │  │ Ledger   │ │ MemPool  │ │ StateStore│ │ LocalNode   │ ││
//! │  │  │ Service  │ │ Service  │ │ Service   │ │ (P2P)       │ ││
//! │  │  └──────────┘ └──────────┘ └──────────┘ └─────────────┘ ││
//! │  │  ┌──────────┐ ┌──────────┐ ┌──────────────────────────┐ ││
//! │  │  │ Plugin   │ │ Service  │ │ Event Handlers           │ ││
//! │  │  │ Manager  │ │ Registry │ │ (Commit, Notify, Log)    │ ││
//! │  │  └──────────┘ └──────────┘ └──────────────────────────┘ ││
//! │  └─────────────────────────────────────────────────────────┘│
//! │  ┌─────────────────────────────────────────────────────────┐│
//! │  │                    Actor System                          ││
//! │  │  ┌──────────┐ ┌──────────┐ ┌──────────┐                 ││
//! │  │  │Blockchain│ │TaskManager│ │TxRouter  │                 ││
//! │  │  │  Actor   │ │  Actor   │ │  Actor   │                 ││
//! │  │  └──────────┘ └──────────┘ └──────────┘                 ││
//! │  └─────────────────────────────────────────────────────────┘│
//! └─────────────────────────────────────────────────────────────┘
//! ```
//!
//! # Key Components
//!
//! - [`NeoSystem`]: Main entry point, owns the actor system and provides public API
//! - [`NeoSystemContext`]: Internal context holding services, event handlers, and state
//! - [`ServiceRegistry`]: Type-safe service discovery (see [`super::registry`])
//! # Thread Safety
//!
//! Both `NeoSystem` and `NeoSystemContext` are designed for concurrent access:
//! - Services are wrapped in `Arc` for shared ownership
//! - Event handlers use `RwLock` for safe concurrent registration
//! - Actor communication is message-based and inherently thread-safe
//!
//! # Lock Ordering
//!
//! To prevent deadlocks, locks must be acquired in this order:
//! 1. `store_cache` (persistence layer)
//! 2. `header_cache` (block headers)
//! 3. `mempool` (transaction pool)
//! 4. `relay_cache` (extensible payloads)
//! 5. Event handler locks (any order among themselves)

use parking_lot::{Mutex, RwLock};

#[derive(Clone, Copy, PartialEq, Eq)]
enum LedgerHydration {
    Complete,
    TrailingWindow,
    CheckpointTip,
    NcspImport { full_chain: bool },
}

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

// Use extracted modules
use super::actors::TransactionRouterHandle;
use super::context::{NeoSystemContext, RECENT_REJECTS_CAPACITY};
use super::event_bus::SystemEventBus;
use super::helpers::{hydration_error, initialise_plugins, to_core_error};
use super::mempool::attach_mempool_callbacks;
use super::relay::{RELAY_CACHE_CAPACITY, RelayExtensibleCache};

use crate::blockchain::{Blockchain, BlockchainCommand, BlockchainHandle};
use crate::mempool::MemoryPool;
use crate::services::StateStoreService as StateStore;
use crate::services::{MempoolService, PeerManagerService, StateStoreService};
use neo_execution::PolicyContract;
use neo_execution::error::{CoreError, CoreResult};
use neo_execution::ledger::{HeaderCache, LedgerContext};
use neo_execution::ledger_contract::LedgerContract;
use neo_p2p::p2p::{
    LocalNode, LocalNodeActor, LocalNodeHandle, TaskManager, TaskManagerHandle, timeouts,
};
use neo_primitives::UInt256;
use neo_primitives::codec::HashSetCache;
use neo_protocol::hardfork::Hardfork;
pub(super) use neo_protocol::protocol_settings::ProtocolSettings;
use neo_storage::persistence::data_cache::DataCacheConfig;
use neo_storage::persistence::{
    StoreCache, StoreFactory, store::Store, store_provider::StoreProvider,
};
#[cfg(test)]
use std::sync::LazyLock;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

// initialise_plugins and to_core_error have been extracted to super::helpers module
#[cfg(test)]
static TEST_SYSTEM_MUTEX: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

// RelayExtensibleEntry, RelayExtensibleCache, and constants have been extracted to super::relay module

/// Central runtime coordinating all services for a Neo node.
///
/// # Lock Ordering
///
/// To prevent deadlocks, locks must be acquired in the following order:
///
/// 1. `context.extensions` (RwLock)
/// 2. `self_ref` (Mutex)
///
/// For `NeoSystemContext`:
/// 1. `system` (RwLock)
/// 2. `current_wallet` (RwLock)
/// 3. `wallet_changed_handlers` (RwLock)
/// 4. `committing_handlers` (RwLock)
/// 5. `committed_handlers` (RwLock)
/// 6. `transaction_added_handlers` (RwLock)
/// 7. `transaction_removed_handlers` (RwLock)
/// 8. `log_handlers` (RwLock)
/// 9. `logging_handlers` (RwLock)
/// 10. `notify_handlers` (RwLock)
/// 11. `memory_pool` (Mutex)
///
/// **Important**: Never hold a lock across an `.await` point. If async operations
/// are needed, clone the data or drop the lock before awaiting.
pub struct NeoSystem {
    settings: ProtocolSettings,
    event_bus: SystemEventBus,
    shutdown_token: CancellationToken,
    core_tasks: Mutex<Vec<JoinHandle<()>>>,
    blockchain: BlockchainHandle,
    pub(crate) local_node: LocalNodeHandle,
    task_manager: TaskManagerHandle,
    tx_router: TransactionRouterHandle,
    store_provider: Arc<dyn StoreProvider>,
    store: Arc<dyn Store>,
    ledger: Arc<LedgerContext>,
    genesis_block: Arc<neo_protocol::payloads::Block>,
    pub(crate) native_services: neo_execution::application_engine::EngineNativeServices,
    state_commit_handlers: Option<Arc<crate::state_service::StateServiceCommitHandlers>>,
    pub(crate) state_reads: Arc<crate::state_reads::StateReadsService>,
    context: Arc<NeoSystemContext>,
    execution_mode: AtomicU8,
    /// Authoritative switch enabling DAG-partitioned Block-STM (`MvMemory`)
    /// execution. Disabled by default.
    block_stm_execution: AtomicBool,
    pub(crate) execution_stats: Arc<super::ExecutionStats>,
    pub(crate) native_method_cache:
        Arc<Mutex<neo_execution::application_engine::NativeContractsCache>>,
    pub(crate) native_engine_pool:
        Arc<Mutex<Vec<neo_execution::application_engine::ApplicationEngine>>>,
    pub(crate) tx_overlay_pool: Arc<Mutex<Vec<neo_storage::persistence::PersistenceDataCache>>>,
    pub(crate) empty_fast_cache: Mutex<Option<super::persistence::SingleEmptyFastCache>>,
    pub(crate) simple_tx_fast_cache: Mutex<Option<super::persistence::SingleSimpleTxFastCache>>,
    pub(crate) self_ref: Mutex<Weak<NeoSystem>>,
    /// Set once a persistence call failed after process-local state may already
    /// have advanced ahead of durable storage. A poisoned instance is
    /// permanently unusable and must be discarded.
    persistence_poisoned: AtomicBool,
    /// Set during graceful load-balancer drain prior to stopping RPC listeners
    /// so readiness probes (`/readyz`, `/healthz`) immediately return `503`
    /// while liveness probes (`/livez`) stay `200 OK` and in-flight requests finish.
    draining: AtomicBool,
}

impl std::fmt::Debug for NeoSystem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NeoSystem")
            .field("execution_mode", &self.execution_mode())
            .field(
                "block_stm_execution",
                &self.is_block_stm_execution_enabled(),
            )
            .field(
                "persistence_poisoned",
                &self
                    .persistence_poisoned
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
            .field(
                "has_state_commit_handlers",
                &self.state_commit_handlers.is_some(),
            )
            .finish_non_exhaustive()
    }
}

impl NeoSystem {
    pub(crate) fn native_method_cache_handle(
        &self,
    ) -> Arc<Mutex<neo_execution::application_engine::NativeContractsCache>> {
        Arc::clone(&self.native_method_cache)
    }

    /// Returns the execution engine selected for normal block persistence.
    pub fn execution_mode(&self) -> super::ExecutionMode {
        super::ExecutionMode::from_code(self.execution_mode.load(Ordering::Relaxed))
    }

    /// Selects the execution engine for subsequent normal block persistence.
    /// Explicit per-call mode APIs are unaffected.
    pub fn set_execution_mode(&self, mode: super::ExecutionMode) {
        self.execution_mode.store(mode.code(), Ordering::Relaxed);
    }

    /// Returns whether DAG-partitioned Block-STM (`MvMemory`) execution is enabled.
    ///
    /// Legacy alias for [`Self::is_block_stm_execution_enabled`].
    pub fn is_parallel_execution_enabled(&self) -> bool {
        self.is_block_stm_execution_enabled()
    }

    /// Enables or disables DAG-partitioned Block-STM (`MvMemory`) execution.
    ///
    /// Legacy alias for [`Self::set_block_stm_execution`]. Both access the same
    /// authoritative switch so disabling either cannot leave split-brain state.
    pub fn set_parallel_execution(&self, enabled: bool) {
        self.set_block_stm_execution(enabled);
    }

    /// Returns whether DAG-partitioned Block-STM (`MvMemory`) execution is enabled.
    pub fn is_block_stm_execution_enabled(&self) -> bool {
        self.block_stm_execution.load(Ordering::Relaxed)
    }

    /// Enables or disables the DAG-partitioned Block-STM (`MvMemory`) scheduler.
    ///
    /// Commit order, receipts, notifications, and storage state stay bit-identical
    /// to canonical serial execution.
    pub fn set_block_stm_execution(&self, enabled: bool) {
        self.block_stm_execution.store(enabled, Ordering::Relaxed);
    }

    /// Enables observation-only persistence profiling.
    ///
    /// Profiling only reads clocks around work the pipeline performs anyway; it
    /// never selects nodes, changes commit order, or alters a result. When this
    /// system owns state handlers their state-root timing sink is attached as
    /// well, so the MPT stage timings reach [`Self::execution_stats`] and the
    /// telemetry surface instead of staying at zero.
    pub fn set_execution_profiling(&self, enabled: bool) {
        let stats = self.execution_stats();
        stats.set_profiling(enabled);

        let Some(handlers) = self.state_commit_handlers() else {
            return;
        };
        super::persistence::install_state_root_profile_sink(&handlers, &stats, enabled);
    }

    /// Returns process-local execution counters for observability.
    pub fn execution_stats(&self) -> Arc<super::ExecutionStats> {
        Arc::clone(&self.execution_stats)
    }

    /// Creates a new `StoreCache` bound to the system's underlying store.
    pub fn store_cache(&self) -> StoreCache {
        self.context.store_cache()
    }

    /// Triggers asynchronous idle reverification of unverified mempool transactions
    /// (for example after restoring a persisted mempool snapshot on startup).
    pub fn schedule_mempool_reverify(&self) {
        let _ = self
            .context
            .blockchain
            .try_send(crate::blockchain::BlockchainCommand::Idle);
    }

    /// Provides direct access to the shared memory pool instance.
    pub fn mempool(&self) -> Arc<Mutex<MemoryPool>> {
        self.context.memory_pool()
    }

    /// Provides access to the pre-consensus multi-dimensional anomalous transaction firewall.
    #[must_use]
    pub fn tx_firewall(&self) -> &Arc<crate::mempool::TxAnomalyFirewall> {
        self.context.tx_firewall()
    }

    /// Installs a TTL-leased blacklist rule in [`TxAnomalyFirewall`] and immediately
    /// evicts matching unconfirmed transactions from the local memory pool.
    ///
    /// Canonical committed blocks are **never** affected by this firewall.
    pub fn blacklist_and_evict(
        &self,
        dimension: crate::mempool::BlacklistDimension,
        ttl_ms: u64,
        reason: impl Into<String>,
        origin: impl Into<String>,
        block_rpc_invoke: bool,
        now_ms: u64,
    ) -> crate::mempool::BlacklistEntry {
        let entry = self.context.tx_firewall().blacklist(
            dimension,
            ttl_ms,
            reason,
            origin,
            block_rpc_invoke,
            now_ms,
        );
        let evicted = {
            let mempool = self.mempool();
            let mut pool = mempool.lock();
            match dimension {
                crate::mempool::BlacklistDimension::TxHash(hash) => {
                    // P2P checks the live lease. A tip-scoped rejection would
                    // outlive it when no new block arrives.
                    usize::from(pool.evict_transaction(
                        &hash,
                        neo_primitives::TransactionRemovalReason::NoLongerValid,
                    ))
                }
                crate::mempool::BlacklistDimension::Sender(sender) => pool.evict_by_sender(
                    &sender,
                    neo_primitives::TransactionRemovalReason::NoLongerValid,
                ),
                crate::mempool::BlacklistDimension::ScriptHash(sh) => pool.evict_by_script_hash(
                    &sh,
                    neo_primitives::TransactionRemovalReason::NoLongerValid,
                ),
                crate::mempool::BlacklistDimension::TargetContract(contract) => pool
                    .evict_by_target_contract(
                        &contract,
                        neo_primitives::TransactionRemovalReason::NoLongerValid,
                    ),
            }
        };
        if evicted > 0 {
            self.context
                .tx_firewall()
                .add_evicted_count(&dimension, evicted);
        }
        let mut updated = entry;
        updated.evicted_count = evicted;
        updated
    }

    /// Returns the current best block index tracked by the system.
    pub fn current_block_index(&self) -> u32 {
        self.context.current_block_index()
    }

    /// Whether the given committed ledger snapshot is still the local signing tip.
    /// Historical cache entries may remain after hydration. Future headers and
    /// fast sync preclude both validator and operator approval at this height.
    #[must_use]
    pub fn signing_tip_is_current(&self, committed: u32) -> bool {
        !self.context.is_fast_sync_mode()
            && self.context.observed_header_height() <= committed
            && self.current_block_index() == committed
    }

    /// Returns the latest committed state root and pruned-mode undo ring when
    /// the canonical state service is enabled on this system.
    pub fn state_undo_context(
        &self,
    ) -> Option<(
        Option<UInt256>,
        &Arc<crate::state_service::undo_ring::StateUndoRing>,
    )> {
        self.state_commit_handlers
            .as_ref()
            .map(|handlers| (handlers.current_root_hash(), handlers.undo_ring()))
    }

    /// Returns `(tip_root_and_height, undo_ring, flat_history)` when the canonical
    /// state service is enabled, keeping `tip_root` and `tip_height` paired cleanly.
    pub fn state_history_context(
        &self,
    ) -> Option<(
        Option<(UInt256, u32)>,
        &Arc<crate::state_service::undo_ring::StateUndoRing>,
        Option<Arc<crate::state_service::FlatHistoryStore>>,
    )> {
        self.state_commit_handlers
            .as_ref()
            .map(|handlers| handlers.history_context())
    }

    /// Enables the opt-in non-blocking Stage-B MPT pipeline (`--state-root-async`).
    ///
    /// Keeping this disabled preserves the default synchronous commit path
    /// (`--state-root-sync` Kill-Switch).
    pub fn enable_async_state_root_pipeline(
        &self,
        config: crate::state_service::AsyncStateRootConfig,
    ) -> CoreResult<()> {
        let handlers = self.state_commit_handlers().ok_or_else(|| {
            CoreError::invalid_operation("state service commit handlers are not enabled")
        })?;
        let state_store = self.state_store()?;
        handlers
            .enable_async_pipeline(self.store(), state_store, config)
            .map_err(|e| CoreError::invalid_operation(&e.message))
    }

    /// Waits until the async Stage-B MPT pipeline has durably committed `height`.
    ///
    /// Returns `Ok(None)` when running in default synchronous mode.
    pub fn wait_until_state_root_height(
        &self,
        height: u32,
        timeout: std::time::Duration,
    ) -> CoreResult<Option<UInt256>> {
        let Some(handlers) = self.state_commit_handlers() else {
            return Ok(None);
        };
        handlers
            .wait_until_height(height, timeout)
            .map_err(|e| CoreError::invalid_operation(&e.message))
    }

    /// Returns whether a failed persistence call permanently poisoned this instance.
    ///
    /// Process-local tip, state-root and callback state may be ahead of durable
    /// storage once a batch commit fails, so a poisoned instance must never persist
    /// again; discard it and reopen storage instead.
    pub fn is_persistence_poisoned(&self) -> bool {
        self.persistence_poisoned.load(Ordering::Acquire)
    }

    /// Marks this instance unusable for further persistence after a partial failure.
    pub(crate) fn poison_persistence(&self) {
        self.persistence_poisoned.store(true, Ordering::Release);
    }

    /// Returns `true` when the node is in graceful pre-shutdown drain mode.
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    /// Enters or exits graceful pre-shutdown drain mode.
    pub fn set_draining(&self, draining: bool) {
        self.draining.store(draining, Ordering::Release);
    }

    /// Rejects persistence on an instance that already suffered a partial failure.
    pub(crate) fn ensure_persistence_live(&self) -> Result<(), String> {
        if self.is_persistence_poisoned() {
            return Err(
                "neo-system persistence is poisoned after an earlier failure advanced \
                 process-local state; discard this instance and reopen storage"
                    .to_string(),
            );
        }
        Ok(())
    }
}

impl NeoSystem {
    /// Bootstraps the runtime and spawns the core actor hierarchy following the C# layout.
    ///
    /// Mirrors the C# constructor overload that accepts protocol settings,
    /// an optional store provider name and a storage path.
    ///
    /// # Arguments
    /// * `settings` - Protocol settings for the network
    /// * `storage_provider` - Optional storage provider (defaults to memory)
    /// * `storage_path` - Optional path for persistent storage
    /// * `state_service_settings` - Optional state service settings for state root calculation
    pub fn new(
        settings: ProtocolSettings,
        storage_provider: Option<Arc<dyn StoreProvider>>,
        storage_path: Option<String>,
    ) -> CoreResult<Arc<Self>> {
        Self::new_with_state_service(settings, storage_provider, storage_path, None)
    }

    /// Creates a new NeoSystem with custom state service settings.
    ///
    /// Use this method when you need to enable state root calculation and validation.
    /// Genesis is persisted before the function returns. Plugins that must observe
    /// genesis should use [`Self::new_with_state_service_deferring_genesis`].
    pub fn new_with_state_service(
        settings: ProtocolSettings,
        storage_provider: Option<Arc<dyn StoreProvider>>,
        storage_path: Option<String>,
        state_service_settings: Option<crate::state_service::StateServiceSettings>,
    ) -> CoreResult<Arc<Self>> {
        Self::open_with_genesis_policy(
            settings,
            storage_provider,
            storage_path,
            state_service_settings,
            true,
        )
    }

    /// Creates a NeoSystem with an explicit speculative prefetch configuration.
    /// Creates a NeoSystem without persisting genesis.
    ///
    /// Register committing handlers, then call [`Self::persist_genesis_if_absent`].
    /// Genesis is the first block those handlers must observe. Persisting it
    /// inside construction drops that block for plugins registered afterwards.
    pub fn new_with_state_service_deferring_genesis(
        settings: ProtocolSettings,
        storage_provider: Option<Arc<dyn StoreProvider>>,
        storage_path: Option<String>,
        state_service_settings: Option<crate::state_service::StateServiceSettings>,
    ) -> CoreResult<Arc<Self>> {
        Self::open_with_genesis_policy(
            settings,
            storage_provider,
            storage_path,
            state_service_settings,
            false,
        )
    }

    /// Opens a NeoSystem without persisting genesis, using O(1) trailing-window
    /// ledger hydration after a verified clean shutdown.
    pub fn new_with_state_service_deferring_genesis_fast_hydration(
        settings: ProtocolSettings,
        storage_provider: Option<Arc<dyn StoreProvider>>,
        storage_path: Option<String>,
        state_service_settings: Option<crate::state_service::StateServiceSettings>,
    ) -> CoreResult<Arc<Self>> {
        Self::open_with_genesis_policy_and_hydration(
            settings,
            storage_provider,
            storage_path,
            state_service_settings,
            false,
            LedgerHydration::TrailingWindow,
        )
    }

    /// Opens a destination for an explicit NCSP restore, without persisting
    /// genesis. A marked database may contain only a prefix of a frame stream.
    /// Do not hydrate the ledger or publish root progress from that prefix.
    /// Unmarked databases always undergo their normal startup checks.
    ///
    /// The caller must verify destination ownership before resetting it, then
    /// complete the restore and reanchor the caches before starting services.
    pub fn new_with_state_service_for_ncsp_import(
        settings: ProtocolSettings,
        storage_provider: Option<Arc<dyn StoreProvider>>,
        storage_path: Option<String>,
        state_service_settings: Option<crate::state_service::StateServiceSettings>,
        full_chain: bool,
    ) -> CoreResult<Arc<Self>> {
        Self::open_with_genesis_policy_and_hydration(
            settings,
            storage_provider,
            storage_path,
            state_service_settings,
            false,
            LedgerHydration::NcspImport { full_chain },
        )
    }

    /// Opens a checkpoint-gated offline replay without re-reading every historical block.
    ///
    /// Online nodes must use the ordinary constructors, which fully hydrate and
    /// validate the persisted chain. The offline caller authenticates the audit
    /// checkpoint and package block before executing any successor.
    pub fn new_with_state_service_deferring_genesis_checkpoint_replay(
        settings: ProtocolSettings,
        storage_provider: Option<Arc<dyn StoreProvider>>,
        storage_path: Option<String>,
        state_service_settings: Option<crate::state_service::StateServiceSettings>,
    ) -> CoreResult<Arc<Self>> {
        Self::open_with_genesis_policy_and_hydration(
            settings,
            storage_provider,
            storage_path,
            state_service_settings,
            false,
            LedgerHydration::CheckpointTip,
        )
    }

    fn open_with_genesis_policy(
        settings: ProtocolSettings,
        storage_provider: Option<Arc<dyn StoreProvider>>,
        storage_path: Option<String>,
        state_service_settings: Option<crate::state_service::StateServiceSettings>,
        persist_genesis: bool,
    ) -> CoreResult<Arc<Self>> {
        Self::open_with_genesis_policy_and_hydration(
            settings,
            storage_provider,
            storage_path,
            state_service_settings,
            persist_genesis,
            LedgerHydration::Complete,
        )
    }

    fn open_with_genesis_policy_and_hydration(
        settings: ProtocolSettings,
        storage_provider: Option<Arc<dyn StoreProvider>>,
        storage_path: Option<String>,
        state_service_settings: Option<crate::state_service::StateServiceSettings>,
        persist_genesis: bool,
        hydration: LedgerHydration,
    ) -> CoreResult<Arc<Self>> {
        #[cfg(test)]
        let _test_guard = TEST_SYSTEM_MUTEX.lock();
        let event_bus = SystemEventBus::new();
        let shutdown_token = CancellationToken::new();
        let settings_arc = Arc::new(settings.clone());
        let genesis_block = Arc::new(neo_execution::ledger::create_genesis_block(&settings));

        let wallet_changed_handlers = Arc::new(RwLock::new(Vec::new()));

        let state_service_enabled = state_service_settings.is_some();
        let state_service_full_state = state_service_settings
            .as_ref()
            .is_none_or(|settings| settings.full_state);

        let store_provider = match storage_provider {
            Some(provider) => provider,
            None => StoreFactory::get_store_provider("Memory").ok_or_else(|| {
                CoreError::invalid_operation("default memory store provider is not registered")
            })?,
        };
        let (store, store_cache_for_hydration) = super::storage::init_store_with_config(
            &store_provider,
            storage_path.as_deref(),
            DataCacheConfig::default(),
        )?;

        let user_agent = format!("/neo-rs:{}/", env!("CARGO_PKG_VERSION"));
        let local_node_state = Arc::new(LocalNode::new(settings_arc.clone(), 10333, user_agent));
        local_node_state.set_seed_list(settings.seed_list.clone());
        let ledger = Arc::new(LedgerContext::default());
        let header_cache = Arc::new(HeaderCache::new());
        // Only the import constructor may defer hydration. A storage error
        // or an unknown marker format must never count as permission.
        let pending_import = if matches!(hydration, LedgerHydration::NcspImport { .. }) {
            let key = crate::snapshot_history::ncsp_import_sentinel_key();
            match store
                .try_get_checked(&key)
                .map_err(to_core_error)?
                .as_ref()
                .map(neo_storage::StorageItem::value)
            {
                None => false,
                Some([1]) => true,
                Some([2, binding @ ..]) if binding.len() == 32 => true,
                Some(_) => {
                    return Err(CoreError::invalid_operation(
                        "unrecognized NCSP import marker",
                    ));
                }
            }
        } else {
            false
        };
        if !pending_import {
            match hydration {
                LedgerHydration::Complete | LedgerHydration::NcspImport { full_chain: true } => {
                    neo_execution::ledger::hydrate_ledger(
                        &store_cache_for_hydration,
                        &ledger,
                        &header_cache,
                    )
                    .map_err(hydration_error)?;
                }
                LedgerHydration::TrailingWindow
                | LedgerHydration::NcspImport { full_chain: false } => {
                    neo_execution::ledger::hydrate_ledger_trailing_window(
                        &store_cache_for_hydration,
                        &ledger,
                        &header_cache,
                    )
                    .map_err(hydration_error)?;
                }
                LedgerHydration::CheckpointTip => {
                    neo_execution::ledger::hydrate_ledger_tip_for_checkpoint_replay(
                        &store_cache_for_hydration,
                        &ledger,
                        &header_cache,
                    )
                    .map_err(hydration_error)?;
                }
            }
        }
        let native_services = neo_execution::native::composition::default_native_services();
        let time_per_block = if pending_import {
            settings.time_per_block()
        } else {
            let current_index = LedgerContract::new()
                .current_index(&store_cache_for_hydration)
                .unwrap_or(0);
            if settings.is_hardfork_enabled(Hardfork::HfEchidna, current_index) {
                PolicyContract::get_milliseconds_per_block_snapshot(&store_cache_for_hydration)
                    .map_or_else(
                        || settings.time_per_block(),
                        |ms| Duration::from_millis(ms as u64),
                    )
            } else {
                settings.time_per_block()
            }
        };
        let memory_pool = Arc::new(Mutex::new(MemoryPool::new_with_time_per_block(
            &settings,
            time_per_block,
        )));
        let relay_cache = Arc::new(RelayExtensibleCache::new(RELAY_CACHE_CAPACITY));
        let state_store = if state_service_enabled {
            use crate::state_service::StateRootStore;
            let state_store = Arc::new(if pending_import {
                StateRootStore::pending_import(
                    store.clone(),
                    store_cache_for_hydration.clone(),
                    settings_arc.clone(),
                )
            } else {
                StateRootStore::new(
                    store.clone(),
                    store_cache_for_hydration.clone(),
                    settings_arc.clone(),
                )
                .map_err(|error| CoreError::invalid_operation(&error.message))?
            });
            let validated_bus = event_bus.clone();
            state_store.set_validated_root_sink(Arc::new(move |event| {
                validated_bus.publish_validated_root_persisted(event);
            }));
            Some(state_store as Arc<dyn StateStoreService>)
        } else {
            None
        };

        let (blockchain, blockchain_ctx, local_node, task_manager, tx_router, core_tasks) =
            spawn_core_tasks(
                &shutdown_token,
                ledger.clone(),
                local_node_state.clone(),
                settings_arc.clone(),
            );
        let context = Arc::new(NeoSystemContext {
            event_bus: event_bus.clone(),
            blockchain: blockchain.clone(),
            local_node: local_node.clone(),
            task_manager: task_manager.clone(),
            tx_router: tx_router.clone(),
            extensions: RwLock::new(std::collections::HashMap::new()),
            wallet_changed_handlers: wallet_changed_handlers.clone(),
            current_wallet: Arc::new(RwLock::new(None)),
            store_provider: store_provider.clone(),
            store: store.clone(),
            genesis_block: genesis_block.clone(),
            ledger: ledger.clone(),
            state_service_enabled,
            state_store: state_store.clone(),
            memory_pool: memory_pool.clone(),
            recent_rejects: Mutex::new(HashSetCache::new(RECENT_REJECTS_CAPACITY)),
            tracked_local_txs: Mutex::new(std::collections::HashMap::new()),
            local_tx_rebroadcast_after: Mutex::new(None),
            tx_firewall: Arc::new(crate::mempool::TxAnomalyFirewall::new()),
            admission_failures_total: std::sync::atomic::AtomicU64::new(0),
            witness_timeouts_total: std::sync::atomic::AtomicU64::new(0),
            header_cache: header_cache.clone(),
            local_node_state: local_node_state.clone(),
            relay_cache: relay_cache.clone(),
            settings: settings_arc.clone(),
            system: RwLock::new(None),
            committing_handlers: Arc::new(RwLock::new(Vec::new())),
            committed_handlers: Arc::new(RwLock::new(Vec::new())),
            transaction_execution_sink: std::sync::OnceLock::new(),
            dropped_transaction_execution_observations: std::sync::atomic::AtomicU64::new(0),
            fast_sync_mode: Arc::new(AtomicBool::new(false)),
            shared_hot_key_cache: (!store.is_in_memory()).then(|| {
                Arc::new(neo_storage::persistence::HotKeyCache::new(
                    neo_storage::persistence::DEFAULT_HOT_KEY_CACHE_CAPACITY,
                    neo_storage::persistence::HOT_KEY_CACHE_SHARDS,
                ))
            }),
        });

        let state_commit_handlers = if state_service_enabled && state_store.is_some() {
            let handlers = Arc::new(
                crate::state_service::commit_handlers::StateServiceCommitHandlers::new_with_full_state(
                    store_cache_for_hydration.clone(),
                    true,
                    state_service_full_state,
                )
                .map_err(|e| CoreError::invalid_operation(&e.message))?,
            );
            context.register_committing_handler(handlers.clone())?;
            context.register_committed_handler(handlers.clone())?;
            Some(handlers)
        } else {
            None
        };

        attach_mempool_callbacks(
            &context,
            &memory_pool,
            local_node.clone(),
            blockchain.clone(),
        );

        attach_system_to_actors(
            &blockchain,
            &blockchain_ctx,
            &local_node_state,
            &task_manager,
            context.clone(),
        )?;

        let system = Arc::new(Self {
            settings,
            event_bus,
            shutdown_token,
            core_tasks: Mutex::new(core_tasks),
            blockchain,
            local_node,
            task_manager,
            tx_router,
            store_provider,
            store,
            ledger,
            genesis_block: genesis_block.clone(),
            native_services,
            state_commit_handlers,
            state_reads: Arc::new(crate::state_reads::StateReadsService::default()),
            context,
            execution_mode: AtomicU8::new(0),
            block_stm_execution: AtomicBool::new(false),
            execution_stats: Arc::new(super::ExecutionStats::default()),
            native_method_cache: Arc::new(Mutex::new(Default::default())),
            native_engine_pool: Arc::new(Mutex::new(Vec::with_capacity(32))),
            tx_overlay_pool: Arc::new(Mutex::new(Vec::with_capacity(16))),
            empty_fast_cache: Mutex::new(None),
            simple_tx_fast_cache: Mutex::new(None),
            self_ref: Mutex::new(Weak::new()),
            persistence_poisoned: AtomicBool::new(false),
            draining: AtomicBool::new(false),
        });

        system.context.set_system(Arc::downgrade(&system));

        {
            let mut weak_guard = system.self_ref.lock();
            *weak_guard = Arc::downgrade(&system);
        }

        if !pending_import && let Some(handlers) = &system.state_commit_handlers {
            handlers
                .recover_from_storage()
                .map_err(|e| CoreError::invalid_operation(&e.message))?;
        }

        initialise_plugins(&system)?;

        if persist_genesis {
            system.persist_genesis_if_absent()?;
        }

        Ok(system)
    }

    /// Records a locally submitted transaction for status queries and optional periodic rebroadcast.
    pub fn track_local_transaction(&self, hash: UInt256, valid_until_block: u32) {
        self.context
            .track_local_transaction(hash, valid_until_block);
    }

    /// Removes a transaction from the local pending tracker (e.g. once confirmed).
    pub fn untrack_local_transaction(&self, hash: &UInt256) {
        self.context.untrack_local_transaction(hash);
    }

    /// Prunes expired and confirmed entries from the local pending tracker.
    pub fn prune_tracked_local_transactions(&self) {
        self.context.prune_tracked_local_transactions();
    }

    /// Returns `true` when `hash` is currently tracked as a locally submitted transaction.
    #[must_use]
    pub fn is_local_transaction_tracked(&self, hash: &UInt256) -> bool {
        self.context.is_local_transaction_tracked(hash)
    }

    /// Returns the count of locally submitted pending transactions currently tracked.
    #[must_use]
    pub fn tracked_local_tx_count(&self) -> usize {
        self.context.tracked_local_tx_count()
    }

    /// Prunes confirmed/expired local transactions and advances one batch of
    /// verified hashes per call. A zero limit prunes without advancing the round.
    pub fn collect_pending_local_txs_for_rebroadcast(&self, max_batch: usize) -> Vec<UInt256> {
        self.context
            .collect_pending_local_txs_for_rebroadcast(max_batch)
    }

    /// Returns `true` when `hash` was rejected since the most recent block persist.
    #[must_use]
    pub fn is_recently_rejected(&self, hash: &UInt256) -> bool {
        self.context.is_recently_rejected(hash)
    }

    /// Persists the canonical genesis block when the ledger does not already
    /// contain it. Committing handlers registered before this call observe genesis.
    ///
    /// A store whose block 0 is not this network's genesis block is refused:
    /// the configured genesis is absent from it, and persisting it would replace
    /// the block every other block builds on.
    pub fn persist_genesis_if_absent(&self) -> CoreResult<()> {
        let genesis_hash = self.genesis_block.hash();
        let store = self.store();
        let snapshot = store.snapshot();
        let store_cache = StoreCache::new_from_snapshot_with_config(
            snapshot,
            DataCacheConfig {
                enable_hot_key_cache: false,
                ..DataCacheConfig::default()
            },
        );
        let ledger_contract = LedgerContract::new();
        if let Some(first) = ledger_contract
            .get_block_hash_by_index(&store_cache, 0)
            .map_err(|e| CoreError::invalid_operation(e.to_string()))?
            && first != genesis_hash
        {
            return Err(CoreError::invalid_operation(format!(
                "the store holds block 0 with hash {first} instead of this network's genesis block {genesis_hash}: it belongs to another network, and its genesis block was not replaced"
            )));
        }
        if !ledger_contract.contains_block(&store_cache, &genesis_hash) {
            tracing::info!(target: "neo", "persisting genesis block to initialize state");
            self.persist_block((*self.genesis_block).clone())
                .map_err(CoreError::invalid_operation)?;
        }
        Ok(())
    }
}

mod services;
use services::{attach_system_to_actors, spawn_core_tasks};

#[cfg(test)]
mod tests;
