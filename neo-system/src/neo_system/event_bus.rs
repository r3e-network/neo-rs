//! Typed broadcast event bus replacing `neo-actors`'s untyped `EventStream`.

use crate::state_service::{PostPersistCommit, ValidatedRootPersisted};
use neo_execution::ledger::{PersistCompleted, PersistFailed, RelayOutcome};
use neo_protocol::execution::ApplicationExecuted;
use tokio::sync::broadcast;

const PERSIST_EVENT_CAPACITY: usize = 4_096;
const RELAY_OUTCOME_CAPACITY: usize = 4_096;
const EXECUTED_EVENT_CAPACITY: usize = 4_096;
const STATE_EVENT_CAPACITY: usize = 1_024;

/// Clonable, typed pub/sub bus scoped to one [`super::NeoSystem`] instance.
#[derive(Clone, Debug)]
pub struct SystemEventBus {
    persist_completed: broadcast::Sender<PersistCompleted>,
    persist_failed: broadcast::Sender<PersistFailed>,
    relay_outcome: broadcast::Sender<RelayOutcome>,
    application_executed: broadcast::Sender<ApplicationExecuted>,
    post_persist_commit: broadcast::Sender<PostPersistCommit>,
    validated_root_persisted: broadcast::Sender<ValidatedRootPersisted>,
}

impl Default for SystemEventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemEventBus {
    /// Creates a new isolated event bus with bounded broadcast buffers.
    pub fn new() -> Self {
        Self {
            persist_completed: broadcast::channel(PERSIST_EVENT_CAPACITY).0,
            persist_failed: broadcast::channel(STATE_EVENT_CAPACITY).0,
            relay_outcome: broadcast::channel(RELAY_OUTCOME_CAPACITY).0,
            application_executed: broadcast::channel(EXECUTED_EVENT_CAPACITY).0,
            post_persist_commit: broadcast::channel(STATE_EVENT_CAPACITY).0,
            validated_root_persisted: broadcast::channel(STATE_EVENT_CAPACITY).0,
        }
    }

    /// Publishes a block persistence completion event.
    pub fn publish_persist_completed(&self, event: PersistCompleted) {
        let _ = self.persist_completed.send(event);
    }

    /// Subscribes to block persistence completion events.
    pub fn subscribe_persist_completed(&self) -> broadcast::Receiver<PersistCompleted> {
        self.persist_completed.subscribe()
    }

    /// Publishes a block persistence failure event.
    pub fn publish_persist_failed(&self, event: PersistFailed) {
        let _ = self.persist_failed.send(event);
    }

    /// Subscribes to block persistence failure events.
    pub fn subscribe_persist_failed(&self) -> broadcast::Receiver<PersistFailed> {
        self.persist_failed.subscribe()
    }

    /// Publishes an inventory relay outcome event.
    pub fn publish_relay_outcome(&self, event: RelayOutcome) {
        let _ = self.relay_outcome.send(event);
    }

    /// Subscribes to inventory relay outcome events.
    pub fn subscribe_relay_outcome(&self) -> broadcast::Receiver<RelayOutcome> {
        self.relay_outcome.subscribe()
    }

    /// Returns `true` when at least one `ApplicationExecuted` subscriber is attached.
    pub fn has_application_executed_subscribers(&self) -> bool {
        self.application_executed.receiver_count() > 0
    }

    /// Publishes an `ApplicationExecuted` receipt event.
    pub fn publish_application_executed(&self, event: ApplicationExecuted) {
        let _ = self.application_executed.send(event);
    }

    /// Subscribes to `ApplicationExecuted` receipt events.
    pub fn subscribe_application_executed(&self) -> broadcast::Receiver<ApplicationExecuted> {
        self.application_executed.subscribe()
    }

    /// Returns `true` when at least one `PostPersistCommit` subscriber is attached.
    pub fn has_post_persist_subscribers(&self) -> bool {
        self.post_persist_commit.receiver_count() > 0
    }

    /// Publishes a `PostPersistCommit` state-root event.
    pub fn publish_post_persist_commit(&self, event: PostPersistCommit) {
        let _ = self.post_persist_commit.send(event);
    }

    /// Subscribes to `PostPersistCommit` state-root events.
    pub fn subscribe_post_persist_commit(&self) -> broadcast::Receiver<PostPersistCommit> {
        self.post_persist_commit.subscribe()
    }

    /// Returns `true` when at least one `ValidatedRootPersisted` subscriber is attached.
    pub fn has_validated_root_persisted_subscribers(&self) -> bool {
        self.validated_root_persisted.receiver_count() > 0
    }

    /// Publishes a `ValidatedRootPersisted` event.
    pub fn publish_validated_root_persisted(&self, event: ValidatedRootPersisted) {
        let _ = self.validated_root_persisted.send(event);
    }

    /// Subscribes to `ValidatedRootPersisted` events.
    pub fn subscribe_validated_root_persisted(
        &self,
    ) -> broadcast::Receiver<ValidatedRootPersisted> {
        self.validated_root_persisted.subscribe()
    }
}
