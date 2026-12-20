//! Service registration and handler wiring for `NeoSystem`.
//!
//! These methods are kept in a dedicated module to keep `core.rs` focused on
//! construction and orchestration.

use std::any::Any;
use std::sync::Arc;

use super::NeoSystem;
use super::context::{NeoSystemContext, TransactionExecutionSink};
use crate::events::{PluginEvent, broadcast_plugin_event};
use crate::events::handlers::{CommittedHandler, CommittingHandler, WalletChangedHandler};
use neo_execution::error::CoreResult;

impl NeoSystem {
    /// Registers a typed extension service instance for later retrieval by `TypeId`.
    pub fn add_service<T, S>(&self, service: S) -> CoreResult<()>
    where
        T: Any + Send + Sync + 'static,
        S: Into<Arc<T>>,
    {
        let service_any: Arc<dyn Any + Send + Sync> = service.into();
        self.context()
            .extensions
            .write()
            .insert(std::any::TypeId::of::<T>(), service_any);
        if self.self_ref.lock().clone().upgrade().is_some() {
            let event = PluginEvent::ServiceAdded {
                service_name: std::any::type_name::<T>().to_string(),
            };
            broadcast_plugin_event(&event);
        }
        Ok(())
    }

    /// Registers a handler invoked before block commit.
    pub fn register_committing_handler(
        &self,
        handler: Arc<dyn CommittingHandler + Send + Sync>,
    ) -> CoreResult<()> {
        self.context().register_committing_handler(handler)
    }

    /// Registers a handler invoked after block commit completes.
    pub fn register_committed_handler(
        &self,
        handler: Arc<dyn CommittedHandler + Send + Sync>,
    ) -> CoreResult<()> {
        self.context().register_committed_handler(handler)
    }

    /// Registers the one-time bounded canonical execution sink.
    pub fn register_transaction_execution_sink(
        &self,
        sink: TransactionExecutionSink,
    ) -> Result<(), TransactionExecutionSink> {
        self.context().register_transaction_execution_sink(sink)
    }

    /// Registers a handler for wallet provider changes.
    pub fn register_wallet_changed_handler(
        &self,
        handler: Arc<dyn WalletChangedHandler + Send + Sync>,
    ) -> CoreResult<()> {
        self.context().register_wallet_changed_handler(handler)
    }

    /// Attaches a wallet provider so wallet-change notifications propagate to handlers.
    pub fn attach_wallet_provider(
        &self,
        provider: Arc<dyn neo_wallets::WalletProvider + Send + Sync>,
    ) -> CoreResult<()> {
        NeoSystemContext::attach_wallet_provider(&self.context(), provider)
    }

    /// Retrieves the registered service of concrete type `T`.
    pub fn get_service<T>(&self) -> CoreResult<Option<Arc<T>>>
    where
        T: Any + Send + Sync + 'static,
    {
        self.context().get_service::<T>()
    }
}
