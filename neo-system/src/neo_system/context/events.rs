//! Event stream, plugin handler registration, diagnostic sinks, and wallet notifications.

use parking_lot::RwLock;
use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;

use neo_actors::EventStreamHandle;
use neo_primitives::{LogEventArgs, LogLevel};
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::error::{CoreError, CoreResult};
use neo_vm::NotifyEventArgs;
use neo_wallets::{Wallet, WalletProvider};

use super::{NeoSystemContext, TransactionExecutionObservation, TransactionExecutionSink};
use crate::events::{PluginEvent, broadcast_plugin_event};
use crate::i_event_handlers::{CommittedHandler, CommittingHandler, WalletChangedHandler};

impl NeoSystemContext {
    /// Broadcasts a plugin lifecycle event to all registered listeners.
    pub fn broadcast_plugin_event(&self, event: PluginEvent) {
        broadcast_plugin_event(&event);
    }

    /// Registers a handler invoked before each block's state is committed.
    pub fn register_committing_handler(
        &self,
        handler: Arc<dyn CommittingHandler + Send + Sync>,
    ) -> CoreResult<()> {
        self.committing_handlers.write().push(handler);
        Ok(())
    }

    /// Registers a handler invoked after each block has been persisted.
    pub fn register_committed_handler(
        &self,
        handler: Arc<dyn CommittedHandler + Send + Sync>,
    ) -> CoreResult<()> {
        self.committed_handlers.write().push(handler);
        Ok(())
    }

    /// Registers the single bounded sink used for canonical execution observations.
    ///
    /// Registration is one-time. Persistence only performs `try_send`; a full or
    /// closed queue is ignored and can never affect the canonical result.
    pub fn register_transaction_execution_sink(
        &self,
        sink: TransactionExecutionSink,
    ) -> Result<(), TransactionExecutionSink> {
        self.transaction_execution_sink.set(sink)
    }

    /// Returns a lock-free snapshot of capacity currently available to canonical persistence.
    ///
    /// A missing, full, or closed sink reports zero so persistence does not allocate
    /// per-transaction staging for evidence that cannot currently be accepted.
    pub(crate) fn transaction_execution_sink_available_capacity(&self) -> usize {
        self.transaction_execution_sink
            .get()
            .filter(|sink| !sink.is_closed())
            .map_or(0, tokio::sync::mpsc::Sender::capacity)
    }

    /// Attempts to enqueue diagnostic evidence without locks, waits, or callbacks.
    pub(crate) fn try_emit_transaction_execution_observation(
        &self,
        observation: TransactionExecutionObservation,
    ) -> bool {
        self.transaction_execution_sink
            .get()
            .is_some_and(|sink| sink.try_send(observation).is_ok())
    }

    /// Returns the number of post-commit observations dropped by the bounded bridge.
    pub fn dropped_transaction_execution_observation_count(&self) -> u64 {
        self.dropped_transaction_execution_observations
            .load(Ordering::Relaxed)
    }

    pub(crate) fn record_dropped_transaction_execution_observations(&self, dropped: usize) {
        let dropped = u64::try_from(dropped).unwrap_or(u64::MAX);
        self.dropped_transaction_execution_observations
            .fetch_add(dropped, Ordering::Relaxed);
    }

    /// Registers a wallet-changed handler and immediately replays the
    /// current wallet to it.
    pub fn register_wallet_changed_handler(
        &self,
        handler: Arc<dyn WalletChangedHandler + Send + Sync>,
    ) -> CoreResult<()> {
        let handler_clone = handler.clone();
        self.wallet_changed_handlers.write().push(handler);
        let current = self.current_wallet.read().clone();
        handler_clone.wallet_provider_wallet_changed_handler(self, current);
        Ok(())
    }

    /// Application-log notification; intentionally a no-op on this context.
    pub fn notify_application_log(&self, _engine: &ApplicationEngine, _args: &LogEventArgs) {}

    /// Logging notification; intentionally a no-op on this context.
    pub fn notify_logging_handlers(&self, _source: &str, _level: LogLevel, _message: &str) {}

    /// Notify-event notification; intentionally a no-op on this context.
    pub fn notify_application_notify(&self, _engine: &ApplicationEngine, _args: &NotifyEventArgs) {}

    /// Updates the active wallet, replays it to registered handlers, and
    /// broadcasts a `WalletChanged` plugin event.
    pub fn notify_wallet_changed(&self, sender: &dyn Any, wallet: Option<Arc<dyn Wallet>>) {
        (*self.current_wallet.write()).clone_from(&wallet);
        let handlers = { self.wallet_changed_handlers.read().clone() };
        for handler in handlers {
            handler.wallet_provider_wallet_changed_handler(sender, wallet.clone());
        }
        let wallet_name = wallet
            .as_ref()
            .map(|w| w.name().to_string())
            .unwrap_or_default();
        self.broadcast_plugin_event(PluginEvent::WalletChanged { wallet_name });
    }

    /// Attaches a wallet provider: spawns a listener thread that forwards
    /// wallet changes into this context for the provider's lifetime.
    pub fn attach_wallet_provider(
        context: &Arc<Self>,
        provider: Arc<dyn WalletProvider + Send + Sync>,
    ) -> CoreResult<()> {
        let receiver = provider.wallet_changed();
        let provider_thread = Arc::clone(&provider);
        let weak_context = Arc::downgrade(context);

        thread::Builder::new()
            .name("wallet-provider-listener".to_string())
            .spawn(move || {
                for wallet in receiver {
                    if let Some(ctx) = weak_context.upgrade() {
                        let sender = provider_thread.as_any();
                        ctx.notify_wallet_changed(sender, wallet.clone());
                    } else {
                        break;
                    }
                }
            })
            .map_err(|err| {
                CoreError::system(format!("failed to spawn wallet provider listener: {err}"))
            })?;
        context.notify_wallet_changed(provider.as_any(), provider.get_wallet());
        Ok(())
    }

    /// Returns the shared registry of committing handlers.
    pub fn committing_handlers(
        &self,
    ) -> Arc<RwLock<Vec<Arc<dyn CommittingHandler + Send + Sync>>>> {
        Arc::clone(&self.committing_handlers)
    }

    /// Returns the shared registry of committed handlers.
    pub fn committed_handlers(&self) -> Arc<RwLock<Vec<Arc<dyn CommittedHandler + Send + Sync>>>> {
        Arc::clone(&self.committed_handlers)
    }

    /// Access to the actor system event stream.
    pub fn event_stream(&self) -> EventStreamHandle {
        self.actor_system.event_stream()
    }
}
