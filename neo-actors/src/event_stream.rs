use super::actor_ref::ActorRef;
use parking_lot::RwLock;
use std::{any::TypeId, collections::HashMap, sync::Arc};

#[derive(Debug, Default)]
pub struct EventStream {
    subscribers: RwLock<HashMap<TypeId, Vec<ActorRef>>>,
}

impl EventStream {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn subscribe<T: 'static + Send>(&self, actor: ActorRef) {
        let mut subs = self.subscribers.write();
        let entry = subs.entry(TypeId::of::<T>()).or_default();
        if !entry.iter().any(|existing| existing == &actor) {
            entry.push(actor);
        }
    }

    pub fn unsubscribe<T: 'static + Send>(&self, actor: &ActorRef) {
        let mut subs = self.subscribers.write();
        if let Some(entry) = subs.get_mut(&TypeId::of::<T>()) {
            entry.retain(|existing| existing != actor);
            if entry.is_empty() {
                subs.remove(&TypeId::of::<T>());
            }
        }
    }

    pub fn unsubscribe_all(&self, actor: &ActorRef) {
        let mut subs = self.subscribers.write();
        subs.retain(|_, entry| {
            entry.retain(|existing| existing != actor);
            !entry.is_empty()
        });
    }

    /// Returns the number of subscribers registered for events of type `T`.
    ///
    /// Publishers that pay per-event construction cost (cloning payloads,
    /// materializing snapshots) consult this so an unsubscribed runtime pays
    /// nothing.
    pub fn subscriber_count<T: 'static + Send>(&self) -> usize {
        self.subscribers
            .read()
            .get(&TypeId::of::<T>())
            .map_or(0, Vec::len)
    }

    pub fn publish<T>(&self, message: T)
    where
        T: Clone + Send + 'static,
    {
        let subs = self.subscribers.read();
        if let Some(entry) = subs.get(&TypeId::of::<T>()) {
            for actor in entry {
                let _ = actor.tell(message.clone());
            }
        }
    }
}

/// Clonable handle for publishing and subscribing to typed actor events.
#[derive(Debug, Clone)]
pub struct EventStreamHandle {
    inner: Arc<EventStream>,
}

impl EventStreamHandle {
    /// Wraps the shared event stream.
    pub fn new(inner: Arc<EventStream>) -> Self {
        Self { inner }
    }

    /// Subscribes `actor` to events of type `T`.
    pub fn subscribe<T: Send + 'static>(&self, actor: ActorRef) {
        self.inner.subscribe::<T>(actor);
    }

    /// Removes `actor` from the subscriber list for events of type `T`.
    pub fn unsubscribe<T: Send + 'static>(&self, actor: &ActorRef) {
        self.inner.unsubscribe::<T>(actor);
    }

    /// Removes `actor` from every subscriber list.
    pub fn unsubscribe_all(&self, actor: &ActorRef) {
        self.inner.unsubscribe_all(actor);
    }

    /// Returns the number of subscribers registered for events of type `T`.
    pub fn subscriber_count<T: Send + 'static>(&self) -> usize {
        self.inner.subscriber_count::<T>()
    }

    /// Publishes `message` to every subscriber of its type.
    pub fn publish<T>(&self, message: T)
    where
        T: Clone + Send + 'static,
    {
        self.inner.publish(message);
    }
}
