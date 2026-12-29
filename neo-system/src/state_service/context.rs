//! Commit-pipeline context port for the state-service subsystem.
//!
//! Phase 1 S3 (Batch A): the commit handlers used to downcast `&dyn Any` to
//! `NeoSystem`/`NeoSystemContext` to reach the registered state store and the
//! actor event stream. This port inverted that joint: the handlers consume a
//! `StateCommitContext`, and the runtime glue (neo-system) supplies an adapter
//! over `NeoSystemContext`. Embedders without a runtime context pass `None`
//! and retain the post-commit fallback in `StateRootStore::accept_local_root`.

use super::commit_handlers::StateServiceError;
use super::services::StateStoreService;
use super::{PostPersistCommit, ValidatedRootPersisted};
use std::sync::Arc;

/// Runtime services required by the state-root commit pipeline.
pub trait StateCommitContext: Send + Sync {
    /// Resolves the registered state-store service, if any.
    fn state_store(&self) -> Result<Option<Arc<dyn StateStoreService>>, StateServiceError>;

    /// Publishes the validated-root-persisted event on the runtime event stream.
    fn publish_validated_root_persisted(&self, event: ValidatedRootPersisted);

    /// Returns whether any runtime subscriber listens for post-persist commits,
    /// so publishers can skip event construction when nobody listens. The
    /// default assumes none.
    fn has_post_persist_subscribers(&self) -> bool {
        false
    }

    /// Returns whether any runtime subscriber listens for validated-root
    /// persistence events. The default assumes none.
    fn has_validated_root_persisted_subscribers(&self) -> bool {
        false
    }

    /// Broadcasts the post-persist commit observation (block, state root,
    /// changeset) on the runtime event stream. Best-effort by contract: it
    /// must never block and never affect the canonical result. The default is
    /// a no-op.
    fn publish_post_persist_commit(&self, event: PostPersistCommit) {
        let _ = event;
    }

    /// Returns whether the runtime is currently in bulk catch-up / fast-sync mode
    /// (allowing non-durable append-only history writes flushed at checkpoints).
    fn is_fast_sync_mode(&self) -> bool {
        false
    }
}

impl StateCommitContext for crate::neo_system::NeoSystemContext {
    fn state_store(&self) -> Result<Option<Arc<dyn StateStoreService>>, StateServiceError> {
        self.state_store_typed()
            .map_err(|error| StateServiceError::new(error.to_string()))
    }

    fn publish_validated_root_persisted(&self, event: ValidatedRootPersisted) {
        self.event_bus().publish_validated_root_persisted(event);
    }

    fn has_post_persist_subscribers(&self) -> bool {
        self.event_bus().has_post_persist_subscribers()
    }

    fn has_validated_root_persisted_subscribers(&self) -> bool {
        self.event_bus().has_validated_root_persisted_subscribers()
    }

    fn publish_post_persist_commit(&self, event: PostPersistCommit) {
        self.event_bus().publish_post_persist_commit(event);
    }

    fn is_fast_sync_mode(&self) -> bool {
        crate::neo_system::NeoSystemContext::is_fast_sync_mode(self)
    }
}
