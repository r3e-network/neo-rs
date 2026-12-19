//! Per-`LocalNode` message handler registry for remote node inbound notifications.
use crate::p2p::events::MessageReceivedHandler;
use parking_lot::RwLock;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Clone)]
pub(crate) struct MessageHandlerEntry {
    pub(crate) id: usize,
    pub(crate) handler: Arc<dyn MessageReceivedHandler + Send + Sync>,
}

/// Instance-scoped registry of inbound message callbacks backed by an immutable
/// `Arc<[MessageHandlerEntry]>` snapshot so per-frame dispatch never allocates or
/// copies a `Vec`, and multiple `LocalNode` instances never bleed handlers.
pub(crate) struct MessageHandlerRegistry {
    next_id: AtomicUsize,
    handlers: RwLock<Arc<[MessageHandlerEntry]>>,
}

impl std::fmt::Debug for MessageHandlerRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let len = self.handlers.read().len();
        f.debug_struct("MessageHandlerRegistry")
            .field("count", &len)
            .finish()
    }
}

impl Default for MessageHandlerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl MessageHandlerRegistry {
    pub(crate) fn new() -> Self {
        Self {
            next_id: AtomicUsize::new(1),
            handlers: RwLock::new(Arc::from([])),
        }
    }

    pub(crate) fn register(
        self: &Arc<Self>,
        handler: Arc<dyn MessageReceivedHandler + Send + Sync>,
    ) -> MessageHandlerSubscription {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let entry = MessageHandlerEntry { id, handler };
        let mut guard = self.handlers.write();
        let mut next = Vec::with_capacity(guard.len() + 1);
        next.extend(guard.iter().cloned());
        next.push(entry);
        *guard = Arc::from(next);
        MessageHandlerSubscription {
            registry: Some(Arc::clone(self)),
            id: Some(id),
        }
    }

    fn remove(&self, id: usize) {
        let mut guard = self.handlers.write();
        if !guard.iter().any(|entry| entry.id == id) {
            return;
        }
        let next: Vec<MessageHandlerEntry> = guard
            .iter()
            .filter(|entry| entry.id != id)
            .cloned()
            .collect();
        *guard = Arc::from(next);
    }

    pub(crate) fn snapshot(&self) -> Arc<[MessageHandlerEntry]> {
        Arc::clone(&self.handlers.read())
    }

    pub(crate) fn with_handlers<T>(&self, mut f: impl FnMut(&[MessageHandlerEntry]) -> T) -> T {
        let snapshot = self.snapshot();
        f(&snapshot)
    }

    #[cfg(test)]
    pub(crate) fn reset(&self) {
        *self.handlers.write() = Arc::from([]);
    }
}

/// Subscription handle returned when registering message-received callbacks on a `LocalNode`.
#[derive(Debug)]
pub struct MessageHandlerSubscription {
    registry: Option<Arc<MessageHandlerRegistry>>,
    id: Option<usize>,
}

impl MessageHandlerSubscription {
    /// Explicitly unregisters the handler associated with this subscription.
    pub fn unregister(mut self) {
        if let (Some(registry), Some(id)) = (self.registry.take(), self.id.take()) {
            registry.remove(id);
        }
    }
}

impl Drop for MessageHandlerSubscription {
    fn drop(&mut self) {
        if let (Some(registry), Some(id)) = (self.registry.take(), self.id.take()) {
            registry.remove(id);
        }
    }
}

/// Removes a previously registered handler using its subscription token.
pub fn unregister_message_received_handler(subscription: MessageHandlerSubscription) {
    subscription.unregister();
}
