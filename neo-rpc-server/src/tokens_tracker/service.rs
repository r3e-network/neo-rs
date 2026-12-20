//! Tokens tracker service handle for RPC queries.

use neo_storage::persistence::store::Store;
use std::sync::Arc;

use super::TokensTracker;
use super::TokensTrackerSettings;

/// Lightweight service wrapper exposing tracker settings, store, and optional runtime batch handle.
#[derive(Clone)]
pub struct TokensTrackerService {
    settings: TokensTrackerSettings,
    store: Arc<dyn Store>,
    runtime: Option<Arc<TokensTracker>>,
}

impl std::fmt::Debug for TokensTrackerService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokensTrackerService")
            .field("settings", &self.settings)
            .field("has_runtime", &self.runtime.is_some())
            .finish_non_exhaustive()
    }
}

impl TokensTrackerService {
    /// Creates a service handle from tracker settings and the backing store.
    pub fn new(settings: TokensTrackerSettings, store: Arc<dyn Store>) -> Self {
        Self {
            settings,
            store,
            runtime: None,
        }
    }

    /// Creates a service handle attached to its live [`TokensTracker`] runtime.
    pub fn with_runtime(
        settings: TokensTrackerSettings,
        store: Arc<dyn Store>,
        runtime: Arc<TokensTracker>,
    ) -> Self {
        Self {
            settings,
            store,
            runtime: Some(runtime),
        }
    }

    /// Returns the tracker settings in effect.
    pub fn settings(&self) -> &TokensTrackerSettings {
        &self.settings
    }

    /// Returns a handle to the backing store.
    pub fn store(&self) -> Arc<dyn Store> {
        Arc::clone(&self.store)
    }

    /// Flushes the underlying token tracker store to disk.
    pub fn flush(&self) {
        self.store.flush();
    }

    /// Begins a multi-block batch commit session on the attached tracker runtime.
    pub fn begin_batch_session(&self) {
        if let Some(runtime) = &self.runtime {
            runtime.begin_batch_session();
        }
    }

    /// Flushes pending batched tracker writes without leaving batch mode.
    pub fn flush_batch_session(&self) -> Result<(), String> {
        if let Some(runtime) = &self.runtime {
            runtime.flush_batch_session()?;
        }
        Ok(())
    }

    /// Flushes pending batched tracker writes and exits batch mode.
    pub fn end_batch_session(&self) -> Result<(), String> {
        if let Some(runtime) = &self.runtime {
            runtime.end_batch_session()?;
        }
        Ok(())
    }
}
