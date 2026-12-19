//! Builder pattern for NeoSystem construction.
//!
//! This module provides a fluent builder interface for creating `NeoSystem` instances
//! with customizable configuration options.

use std::sync::Arc;

use neo_execution::error::CoreResult;
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_storage::persistence::store_provider::StoreProvider;

use super::NeoSystem;
use crate::events::handlers::{CommittedHandler, CommittingHandler};

/// Builder for constructing a `NeoSystem` instance.
///
/// # Example
///
/// ```ignore
/// use neo_system::NeoSystemBuilder;
/// use neo_protocol::protocol_settings::ProtocolSettings;
///
/// let system = NeoSystemBuilder::new()
///     .with_settings(ProtocolSettings::mainnet())
///     .with_storage_path("/data/neo")
///     .build()?;
/// ```
#[derive(Default)]
#[must_use]
pub struct NeoSystemBuilder {
    settings: Option<ProtocolSettings>,
    storage_provider: Option<Arc<dyn StoreProvider>>,
    storage_path: Option<String>,
    execution_mode: Option<super::ExecutionMode>,
    parallel_execution: Option<bool>,
    block_stm_execution: Option<bool>,
    execution_profiling: Option<bool>,
    async_state_root: Option<crate::state_service::AsyncStateRootConfig>,
    committing_handlers: Vec<Arc<dyn CommittingHandler + Send + Sync>>,
    committed_handlers: Vec<Arc<dyn CommittedHandler + Send + Sync>>,
}

impl std::fmt::Debug for NeoSystemBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NeoSystemBuilder")
            .field("has_settings", &self.settings.is_some())
            .field(
                "storage_provider",
                &self
                    .storage_provider
                    .as_ref()
                    .map(|provider| provider.name()),
            )
            .field("storage_path", &self.storage_path)
            .field("execution_mode", &self.execution_mode)
            .field("parallel_execution", &self.parallel_execution)
            .field("block_stm_execution", &self.block_stm_execution)
            .field("execution_profiling", &self.execution_profiling)
            .field("async_state_root", &self.async_state_root.is_some())
            .field("committing_handlers", &self.committing_handlers.len())
            .field("committed_handlers", &self.committed_handlers.len())
            .finish_non_exhaustive()
    }
}

impl NeoSystemBuilder {
    /// Creates a new builder with default settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the protocol settings for the system.
    ///
    /// If not specified, defaults to mainnet settings.
    pub fn with_settings(mut self, settings: ProtocolSettings) -> Self {
        self.settings = Some(settings);
        self
    }

    /// Sets the storage provider for persistence.
    ///
    /// If not specified, defaults to the memory store provider.
    pub fn with_storage_provider(mut self, provider: Arc<dyn StoreProvider>) -> Self {
        self.storage_provider = Some(provider);
        self
    }

    /// Sets the storage path for the database.
    ///
    /// This is typically a directory path where RocksDB or other
    /// persistent storage will write data.
    pub fn with_storage_path(mut self, path: impl Into<String>) -> Self {
        self.storage_path = Some(path.into());
        self
    }

    /// Selects the execution engine (`Auto`, `Canonical`, etc.) for block persistence.
    pub fn with_execution_mode(mut self, mode: super::ExecutionMode) -> Self {
        self.execution_mode = Some(mode);
        self
    }

    /// Enables or disables speculative parallel transaction execution.
    pub fn with_parallel_execution(mut self, enabled: bool) -> Self {
        self.parallel_execution = Some(enabled);
        self
    }

    /// Enables or disables DAG-partitioned Block-STM (`MvMemory`) execution.
    pub fn with_block_stm_execution(mut self, enabled: bool) -> Self {
        self.block_stm_execution = Some(enabled);
        self
    }

    /// Enables or disables observation-only persistence stage profiling.
    pub fn with_execution_profiling(mut self, enabled: bool) -> Self {
        self.execution_profiling = Some(enabled);
        self
    }

    /// Enables the opt-in non-blocking Stage-B MPT pipeline (`--state-root-async`).
    pub fn with_async_state_root(
        mut self,
        config: crate::state_service::AsyncStateRootConfig,
    ) -> Self {
        self.async_state_root = Some(config);
        self
    }

    /// Attaches a custom ExEx / indexer committing handler during node assembly.
    pub fn with_committing_handler(
        mut self,
        handler: Arc<dyn CommittingHandler + Send + Sync>,
    ) -> Self {
        self.committing_handlers.push(handler);
        self
    }

    /// Attaches a custom ExEx / indexer committed handler during node assembly.
    pub fn with_committed_handler(
        mut self,
        handler: Arc<dyn CommittedHandler + Send + Sync>,
    ) -> Self {
        self.committed_handlers.push(handler);
        self
    }

    /// Configures the builder for mainnet operation.
    pub fn mainnet(mut self) -> Self {
        self.settings = Some(ProtocolSettings::mainnet());
        self
    }

    /// Configures the builder for testnet operation.
    pub fn testnet(mut self) -> Self {
        self.settings = Some(ProtocolSettings::testnet());
        self
    }

    /// Builds the `NeoSystem` instance.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The actor system fails to initialize
    /// - The storage provider fails to create a store
    /// - Plugin initialization fails
    /// - The async state-root pipeline is requested without state commit handlers
    pub fn build(self) -> CoreResult<Arc<NeoSystem>> {
        let settings = self.settings.unwrap_or_else(ProtocolSettings::mainnet);
        let has_exex_handlers =
            !self.committing_handlers.is_empty() || !self.committed_handlers.is_empty();
        let system = if has_exex_handlers {
            NeoSystem::new_with_state_service_deferring_genesis(
                settings,
                self.storage_provider,
                self.storage_path,
                None,
            )?
        } else {
            NeoSystem::new(settings, self.storage_provider, self.storage_path)?
        };
        if let Some(mode) = self.execution_mode {
            system.set_execution_mode(mode);
        }
        if let Some(enabled) = self.parallel_execution {
            system.set_parallel_execution(enabled);
        }
        if let Some(enabled) = self.block_stm_execution {
            system.set_block_stm_execution(enabled);
        }
        if let Some(enabled) = self.execution_profiling {
            system.set_execution_profiling(enabled);
        }
        if let Some(config) = self.async_state_root {
            system.enable_async_state_root_pipeline(config)?;
        }
        for handler in self.committing_handlers {
            system.register_committing_handler(handler)?;
        }
        for handler in self.committed_handlers {
            system.register_committed_handler(handler)?;
        }
        if has_exex_handlers {
            system.persist_genesis_if_absent()?;
        }
        Ok(system)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_creates_with_defaults() {
        // Just verify the builder can be constructed
        let builder = NeoSystemBuilder::new();
        assert!(builder.settings.is_none());
        assert!(builder.storage_provider.is_none());
        assert!(builder.storage_path.is_none());
    }

    #[test]
    fn builder_chain_methods() {
        let builder = NeoSystemBuilder::new()
            .mainnet()
            .with_storage_path("/tmp/neo-test");

        assert!(builder.settings.is_some());
        assert_eq!(builder.storage_path, Some("/tmp/neo-test".to_string()));
    }

    #[test]
    fn builder_testnet_sets_settings() {
        let builder = NeoSystemBuilder::new().testnet();
        assert!(builder.settings.is_some());
        // Testnet has different network magic
        assert_eq!(builder.settings.unwrap().network, 0x3554334E);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn builder_applies_execution_sdk_options() {
        let system = NeoSystemBuilder::new()
            .with_settings(ProtocolSettings::default())
            .with_execution_mode(super::super::ExecutionMode::Auto)
            .with_parallel_execution(true)
            .with_block_stm_execution(true)
            .with_execution_profiling(true)
            .build()
            .expect("build system");
        assert_eq!(system.execution_mode(), super::super::ExecutionMode::Auto);
        assert!(system.is_parallel_execution_enabled());
        assert!(system.is_block_stm_execution_enabled());
        system.shutdown().await.expect("shutdown");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn builder_registers_exex_committing_and_committed_handlers() {
        use std::any::Any;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingHandler {
            committing: AtomicUsize,
            committed: AtomicUsize,
        }
        impl CommittingHandler for CountingHandler {
            fn blockchain_committing_handler(
                &self,
                _system: &dyn Any,
                _block: &neo_protocol::payloads::Block,
                _snapshot: &neo_storage::persistence::PersistenceDataCache,
                _executed: &[neo_protocol::execution::ApplicationExecuted],
            ) {
                self.committing.fetch_add(1, Ordering::Relaxed);
            }
        }
        impl CommittedHandler for CountingHandler {
            fn blockchain_committed_handler(
                &self,
                _system: &dyn Any,
                _block: &neo_protocol::payloads::Block,
            ) {
                self.committed.fetch_add(1, Ordering::Relaxed);
            }
        }

        let handler = Arc::new(CountingHandler {
            committing: AtomicUsize::new(0),
            committed: AtomicUsize::new(0),
        });
        let system = NeoSystemBuilder::new()
            .with_settings(ProtocolSettings::default())
            .with_committing_handler(
                Arc::clone(&handler) as Arc<dyn CommittingHandler + Send + Sync>
            )
            .with_committed_handler(Arc::clone(&handler) as Arc<dyn CommittedHandler + Send + Sync>)
            .build()
            .expect("build system with ExEx handlers");
        assert_eq!(handler.committing.load(Ordering::Relaxed), 1);
        assert_eq!(handler.committed.load(Ordering::Relaxed), 1);
        system.shutdown().await.expect("shutdown");
    }
}
