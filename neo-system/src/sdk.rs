//! Embeddable Node-as-a-Library SDK (`NeoNodeBuilder`).
//!
//! Lets downstream Rust applications (custom AppChains, indexers, arbitrage
//! simulators, and verification harnesses) assemble a complete `neo-rs` node
//! runtime backed by `MDBX + StaticFiles`, `PathTrie`, `FlatHistoryStore`,
//! optional async Stage-B state-root pipelining, and `Block-STM` execution in
//! a few lines of code without going through CLI parsing.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;

use crate::state_service::{
    AsyncStateRootConfig, FlatHistoryStore, StateServiceSettings, StaticFileConfig,
    UnhandledExceptionPolicy,
};
use crate::{ExecutionMode, NeoSystem, NeoSystemBuilder};
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::StoreProvider;

/// Error returned by [`NeoNodeBuilder::build`].
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct NeoNodeBuilderError(String);

impl NeoNodeBuilderError {
    fn msg(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

type Result<T> = std::result::Result<T, NeoNodeBuilderError>;

#[cfg(feature = "mdbx")]
use neo_storage::persistence::providers::mdbx::{
    MdbxConfig, MdbxStoreProvider, MdbxSyncProfile, TieringPolicy,
};
#[cfg(feature = "mdbx")]
use neo_storage::persistence::storage::StorageConfig;

/// Fluent builder for embedding a `neo-rs` full or archival-history node.
///
/// Defaults to MainNet settings, ephemeral in-memory storage, `Auto` execution,
/// serial execution (`block_stm = false`), and `PathTrie` state roots when
/// state service is enabled.
#[must_use]
pub struct NeoNodeBuilder {
    settings: ProtocolSettings,
    storage_dir: Option<PathBuf>,
    custom_provider: Option<Arc<dyn StoreProvider>>,
    #[cfg(feature = "mdbx")]
    sync_profile: MdbxSyncProfile,
    #[cfg(feature = "mdbx")]
    tiering: TieringPolicy,
    state_service: Option<StateServiceSettings>,
    enable_flat_history: bool,
    async_state_root: Option<AsyncStateRootConfig>,
    execution_mode: ExecutionMode,
    block_stm: bool,
    profiling: bool,
}

impl std::fmt::Debug for NeoNodeBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NeoNodeBuilder")
            .field("network", &self.settings.network)
            .field("storage_dir", &self.storage_dir)
            .field("has_custom_provider", &self.custom_provider.is_some())
            .field("state_service_enabled", &self.state_service.is_some())
            .field("enable_flat_history", &self.enable_flat_history)
            .field("async_state_root", &self.async_state_root.is_some())
            .field("execution_mode", &self.execution_mode)
            .field("block_stm", &self.block_stm)
            .field("profiling", &self.profiling)
            .finish_non_exhaustive()
    }
}

impl Default for NeoNodeBuilder {
    fn default() -> Self {
        Self::new(ProtocolSettings::mainnet())
    }
}

impl NeoNodeBuilder {
    /// Creates a builder targeting the specified [`ProtocolSettings`].
    pub fn new(settings: ProtocolSettings) -> Self {
        Self {
            settings,
            storage_dir: None,
            custom_provider: None,
            #[cfg(feature = "mdbx")]
            sync_profile: MdbxSyncProfile::Durable,
            #[cfg(feature = "mdbx")]
            tiering: TieringPolicy::default(),
            state_service: None,
            enable_flat_history: true,
            async_state_root: None,
            execution_mode: ExecutionMode::Auto,
            block_stm: false,
            profiling: false,
        }
    }

    /// Targets Neo N3 MainNet with canonical protocol parameters.
    pub fn mainnet() -> Self {
        Self::new(ProtocolSettings::mainnet())
    }

    /// Targets Neo N3 TestNet with canonical protocol parameters.
    pub fn testnet() -> Self {
        Self::new(ProtocolSettings::testnet())
    }

    /// Persists chain state in `MDBX + StaticFiles` under `dir` (requires `mdbx` feature).
    pub fn with_storage_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.storage_dir = Some(dir.into());
        self
    }

    /// Supplies a custom [`StoreProvider`] (overrides `with_storage_dir`).
    pub fn with_storage_provider(mut self, provider: Arc<dyn StoreProvider>) -> Self {
        self.custom_provider = Some(provider);
        self
    }

    /// Sets the `MDBX` durability profile (`Durable`, `CatchUp`, or `FastSync`).
    #[cfg(feature = "mdbx")]
    pub fn with_mdbx_sync_profile(mut self, profile: MdbxSyncProfile) -> Self {
        self.sync_profile = profile;
        self
    }

    /// Sets the hot/cold `MDBX` + `StaticFiles` tiering policy.
    #[cfg(feature = "mdbx")]
    pub fn with_mdbx_tiering(mut self, tiering: TieringPolicy) -> Self {
        self.tiering = tiering;
        self
    }

    /// Enables the canonical state service using pruned `PathTrie` storage (`full_state = false`)
    /// paired with durable [`FlatHistoryStore`] reverse deltas when persisted on disk.
    pub fn with_state_service(mut self, full_state: bool) -> Self {
        self.state_service = Some(StateServiceSettings {
            full_state,
            path: String::new(),
            network: self.settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: UnhandledExceptionPolicy::StopPlugin,
        });
        self
    }

    /// Controls whether pruned `PathTrie` nodes attach `<storage_dir>/history` for
    /// restart-safe historical state proofs (enabled by default).
    pub fn with_flat_history(mut self, enabled: bool) -> Self {
        self.enable_flat_history = enabled;
        self
    }

    /// Enables the non-blocking Stage-B async MPT pipeline with `config`.
    pub fn with_async_state_root(mut self, config: AsyncStateRootConfig) -> Self {
        self.async_state_root = Some(config);
        self
    }

    /// Selects the execution mode (`Auto` vs `Canonical`).
    pub fn with_execution_mode(mut self, mode: ExecutionMode) -> Self {
        self.execution_mode = mode;
        self
    }

    /// Enables or disables DAG-partitioned `Block-STM` (`MvMemory`) execution.
    pub fn with_block_stm(mut self, enabled: bool) -> Self {
        self.block_stm = enabled;
        self
    }

    /// Enables observation-only execution profiling.
    pub fn with_profiling(mut self, enabled: bool) -> Self {
        self.profiling = enabled;
        self
    }

    /// Builds and starts the configured [`NeoSystem`].
    pub fn build(self) -> Result<Arc<NeoSystem>> {
        let storage_path_str = self
            .storage_dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());

        let provider: Option<Arc<dyn StoreProvider>> = if let Some(custom) = self.custom_provider {
            Some(custom)
        } else if let Some(ref dir) = self.storage_dir {
            #[cfg(feature = "mdbx")]
            {
                let cfg = MdbxConfig::from_storage_config(StorageConfig {
                    path: dir.clone(),
                    ..StorageConfig::default()
                })
                .with_sync_profile(self.sync_profile)
                .with_tiering(self.tiering);
                Some(Arc::new(MdbxStoreProvider::new(cfg)))
            }
            #[cfg(not(feature = "mdbx"))]
            {
                let _ = dir;
                return Err(NeoNodeBuilderError::msg(
                    "NeoNodeBuilder::with_storage_dir requires the `mdbx` feature",
                ));
            }
        } else {
            None
        };

        let system = if let Some(state_settings) = self.state_service {
            let sys = NeoSystem::new_with_state_service_deferring_genesis(
                self.settings,
                provider,
                storage_path_str,
                Some(state_settings),
            )
            .map_err(|e| {
                NeoNodeBuilderError::msg(format!(
                    "failed to initialize NeoSystem with state service: {e}"
                ))
            })?;
            sys.set_execution_mode(self.execution_mode);
            sys.set_block_stm_execution(self.block_stm);
            sys.set_execution_profiling(self.profiling);
            if self.enable_flat_history
                && let Some(handlers) = sys.state_commit_handlers()
                && !handlers.is_full_state()
                && let Some(ref dir) = self.storage_dir
            {
                let history_dir = dir.join("history");
                let history =
                    FlatHistoryStore::open(&history_dir, StaticFileConfig::default(), false)
                        .map_err(|e| {
                            NeoNodeBuilderError::msg(format!(
                                "failed to open flat history store at {}: {e}",
                                history_dir.display()
                            ))
                        })?;
                handlers.set_flat_history(Some(Arc::new(history)));
            }
            if let Some(async_cfg) = self.async_state_root {
                sys.enable_async_state_root_pipeline(async_cfg)
                    .map_err(|e| {
                        NeoNodeBuilderError::msg(format!(
                            "failed to start async Stage-B state-root pipeline: {e}"
                        ))
                    })?;
            }
            sys.persist_genesis_if_absent().map_err(|e| {
                NeoNodeBuilderError::msg(format!("failed to persist genesis block: {e}"))
            })?;
            sys
        } else {
            let mut builder = NeoSystemBuilder::new()
                .with_settings(self.settings)
                .with_execution_mode(self.execution_mode)
                .with_block_stm_execution(self.block_stm)
                .with_execution_profiling(self.profiling);
            if let Some(p) = provider {
                builder = builder.with_storage_provider(p);
            }
            if let Some(path) = storage_path_str {
                builder = builder.with_storage_path(path);
            }
            builder
                .build()
                .map_err(|e| NeoNodeBuilderError::msg(format!("failed to build NeoSystem: {e}")))?
        };

        Ok(system)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn builder_creates_in_memory_node_with_block_stm_and_shuts_down() {
        let sys = NeoNodeBuilder::testnet()
            .with_execution_mode(ExecutionMode::Auto)
            .with_block_stm(true)
            .with_state_service(false)
            .build()
            .expect("build embedded node");
        assert!(sys.is_block_stm_execution_enabled());
        assert_eq!(sys.current_block_index(), 0);
        sys.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "mdbx")]
    #[tokio::test(flavor = "multi_thread")]
    async fn builder_mdbx_path_trie_attaches_flat_history_and_persists_blocks() {
        use neo_primitives::{UInt160, UInt256};
        use neo_protocol::payloads::block::Block;

        let dir = tempfile::tempdir().expect("tempdir");
        let sys = NeoNodeBuilder::testnet()
            .with_storage_dir(dir.path())
            .with_state_service(false)
            .with_flat_history(true)
            .with_block_stm(true)
            .build()
            .expect("build mdbx embedded node");

        let handlers = sys.state_commit_handlers().expect("state handlers");
        assert!(!handlers.is_full_state());
        assert!(handlers.flat_history().is_some());

        let mut block = Block::new();
        block.header.set_index(1);
        block.header.set_prev_hash(sys.genesis_block().hash());
        block.header.set_merkle_root(UInt256::zero());
        block.header.set_timestamp(1_700_000_015_000);
        block.header.set_next_consensus(UInt160::zero());
        sys.persist_block(block).expect("persist block 1");
        assert_eq!(sys.current_block_index(), 1);
        assert_eq!(handlers.flat_history().expect("history").next_height(), 2);
        sys.shutdown().await.expect("shutdown");
    }
}
