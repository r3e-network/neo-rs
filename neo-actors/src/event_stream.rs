use super::actor_ref::ActorRef;
use parking_lot::RwLock;
use std::{
    any::TypeId,
    collections::HashMap,
    sync::Arc,
    sync::atomic::{AtomicUsize, Ordering},
};

#[derive(Debug, Default)]
pub struct EventStream {
    subscribers: RwLock<HashMap<TypeId, Vec<ActorRef>>>,
    /// Total number of subscribers across every event type. Lets the common
    /// unsubscribed case answer `subscriber_count`/`publish` without taking the
    /// map lock.
    total_subscribers: AtomicUsize,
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
            self.total_subscribers.fetch_add(1, Ordering::Release);
        }
    }

    pub fn unsubscribe<T: 'static + Send>(&self, actor: &ActorRef) {
        let mut subs = self.subscribers.write();
        if let Some(entry) = subs.get_mut(&TypeId::of::<T>()) {
            let before = entry.len();
            entry.retain(|existing| existing != actor);
            let removed = before - entry.len();
            if removed != 0 {
                self.total_subscribers.fetch_sub(removed, Ordering::Release);
            }
            if entry.is_empty() {
                subs.remove(&TypeId::of::<T>());
            }
        }
    }

    pub fn unsubscribe_all(&self, actor: &ActorRef) {
        let mut subs = self.subscribers.write();
        let mut removed_total = 0usize;
        subs.retain(|_, entry| {
            let before = entry.len();
            entry.retain(|existing| existing != actor);
            removed_total += before - entry.len();
            !entry.is_empty()
        });
        if removed_total != 0 {
            self.total_subscribers
                .fetch_sub(removed_total, Ordering::Release);
        }
    }

    /// Returns the number of subscribers registered for events of type `T`.
    ///
    /// Publishers that pay per-event construction cost (cloning payloads,
    /// materializing snapshots) consult this so an unsubscribed runtime pays
    /// nothing.
    pub fn subscriber_count<T: 'static + Send>(&self) -> usize {
        if self.total_subscribers.load(Ordering::Acquire) == 0 {
            return 0;
        }
        self.subscribers
            .read()
            .get(&TypeId::of::<T>())
            .map_or(0, Vec::len)
    }

    pub fn publish<T>(&self, message: T)
    where
        T: Clone + Send + 'static,
    {
        if self.total_subscribers.load(Ordering::Acquire) == 0 {
            return;
        }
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
