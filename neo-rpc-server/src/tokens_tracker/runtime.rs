//! TokensTracker runtime.
//!
//! Provides balance/transfer indexing for NEP-17/NEP-11 standards. This struct is
//! registered as a committing/committed handler to process block events.

use super::settings::TokensTrackerSettings;
use super::trackers::nep_11::Nep11Tracker;
use super::trackers::nep_17::Nep17Tracker;
use super::trackers::tracker_base::Tracker;
use neo_execution::ledger::ApplicationExecuted;
use neo_primitives::panic_message;
use neo_protocol::payloads::Block;
use neo_storage::persistence::{PersistenceDataCache, Store};
use neo_system::NeoSystem;
use neo_system::events::handlers::{CommittedHandler, CommittingHandler};
use parking_lot::RwLock;
use std::any::Any;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::error;

/// Runtime handler for token balance/transfer tracking.
///
/// Implements `CommittingHandler` and `CommittedHandler` to index
/// token transfers during block commits.
pub struct TokensTracker {
    settings: TokensTrackerSettings,
    trackers: RwLock<Vec<Box<dyn Tracker>>>,
    disabled: AtomicBool,
    batch_session_active: AtomicBool,
}

impl std::fmt::Debug for TokensTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokensTracker")
            .field("settings", &self.settings)
            .field("disabled", &self.disabled.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl TokensTracker {
    /// Creates a new TokensTracker with the given configuration.
    ///
    /// # Arguments
    ///
    /// * `settings` - Tracker configuration
    /// * `db` - Database store for balance/transfer data
    /// * `neo_system` - Reference to the Neo system
    pub fn new(
        settings: TokensTrackerSettings,
        db: Arc<dyn Store>,
        neo_system: Arc<NeoSystem>,
    ) -> Self {
        let mut trackers: Vec<Box<dyn Tracker>> = Vec::new();

        if settings.enabled_nep17() {
            trackers.push(Box::new(Nep17Tracker::with_retention(
                Arc::clone(&db),
                settings.max_results,
                settings.track_history,
                settings.retention_blocks,
                Arc::clone(&neo_system),
            )));
        }

        if settings.enabled_nep11() {
            trackers.push(Box::new(Nep11Tracker::with_retention(
                Arc::clone(&db),
                settings.max_results,
                settings.track_history,
                settings.retention_blocks,
                Arc::clone(&neo_system),
            )));
        }

        Self {
            settings,
            trackers: RwLock::new(trackers),
            disabled: AtomicBool::new(false),
            batch_session_active: AtomicBool::new(false),
        }
    }

    /// Begins a multi-block batch commit session so writes accumulate in one snapshot per tracker.
    pub fn begin_batch_session(&self) {
        self.batch_session_active.store(true, Ordering::Release);
    }

    /// Commits pending batched writes on every tracker while keeping batch mode active.
    pub fn flush_batch_session(&self) -> Result<(), String> {
        let mut first_err: Option<String> = None;
        let mut trackers = self.trackers.write();
        for tracker in trackers.iter_mut() {
            if let Err(err) = tracker.commit()
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    /// Commits pending batched writes on every tracker and exits batch mode.
    pub fn end_batch_session(&self) -> Result<(), String> {
        let result = self.flush_batch_session();
        self.batch_session_active.store(false, Ordering::Release);
        result
    }

    /// Indexes one executed block directly against all configured trackers
    /// (used by isolated offline parallel replay workers over a
    /// [`neo_storage::persistence::DeltaRecordingStore`]).
    pub fn index_block_direct(
        &self,
        block: &Block,
        snapshot: &PersistenceDataCache,
        application_executed_list: &[ApplicationExecuted],
    ) -> Result<(), String> {
        if self.disabled.load(Ordering::Relaxed) {
            return Ok(());
        }
        let batch_active = self.batch_session_active.load(Ordering::Acquire);
        let mut trackers = self.trackers.write();
        for tracker in trackers.iter_mut() {
            if !batch_active || !tracker.base_mut().has_open_snapshot() {
                tracker.reset_batch();
            }
            tracker.on_persist(block, snapshot, application_executed_list);
            if !batch_active {
                tracker.commit()?;
            }
        }
        Ok(())
    }

    /// Returns a reference to the settings.
    pub fn settings(&self) -> &TokensTrackerSettings {
        &self.settings
    }

    fn handle_panic(&self, tracker: &str, action: &str, payload: Box<dyn Any + Send>) -> bool {
        let message = panic_message(payload.as_ref(), "panic");
        self.handle_failure(tracker, action, "panicked", message)
    }

    fn handle_error(&self, tracker: &str, action: &str, error_message: String) -> bool {
        self.handle_failure(tracker, action, "failed", error_message)
    }

    fn handle_failure(
        &self,
        tracker: &str,
        action: &str,
        outcome: &'static str,
        error_message: String,
    ) -> bool {
        match self.settings.exception_policy {
            neo_primitives::UnhandledExceptionPolicy::Ignore => return true,
            _ => {
                error!(
                    target: "neo::tokens_tracker",
                    track = tracker,
                    action,
                    error = error_message,
                    "tokens tracker {outcome}"
                );
            }
        }

        self.apply_exception_policy()
    }

    fn apply_exception_policy(&self) -> bool {
        self.settings
            .exception_policy
            .apply(|| self.disabled.store(true, Ordering::Relaxed))
    }

    /// The committing system when it runs the tracked network and the tracker is enabled.
    fn active_system<'a>(&self, system: Option<&'a NeoSystem>) -> Option<&'a NeoSystem> {
        let system = system?;
        (system.settings().network == self.settings.network
            && !self.disabled.load(Ordering::Relaxed))
        .then_some(system)
    }

    /// Runs `step` on every tracker, in order, until one step fails under the
    /// exception policy. `step` receives the tracker's name for reporting.
    fn for_each_tracker(&self, mut step: impl FnMut(&str, &mut dyn Tracker) -> bool) {
        let mut trackers = self.trackers.write();
        for tracker in trackers.iter_mut() {
            if self.disabled.load(Ordering::Relaxed) {
                break;
            }
            let track_name = tracker.track_name().to_string();
            if !step(&track_name, tracker.as_mut()) {
                break;
            }
        }
    }

    /// Runs `f` under the exception policy, reporting a panic, an error or a
    /// policy verdict as a tracker failure; returns whether to carry on.
    fn run_tracker_step(
        &self,
        tracker: &str,
        action: &str,
        f: impl FnOnce() -> Result<(), String>,
    ) -> bool {
        match panic::catch_unwind(AssertUnwindSafe(f)) {
            Ok(Ok(())) => true,
            Ok(Err(err)) => self.handle_error(tracker, action, err),
            Err(payload) => self.handle_panic(tracker, action, payload),
        }
    }
}

impl CommittingHandler for TokensTracker {
    fn run_during_fast_sync(&self) -> bool {
        true
    }

    fn requires_ledger_writes_visible_in_snapshot(&self) -> bool {
        // Trackers read only `ContractManagement` / `GasToken` / `NeoToken`
        // state from the committing snapshot, never `LedgerContract` keys.
        false
    }

    fn blockchain_committing_handler(
        &self,
        system: Option<&NeoSystem>,
        block: &Block,
        snapshot: &PersistenceDataCache,
        application_executed_list: &[ApplicationExecuted],
    ) {
        if self.active_system(system).is_none() {
            return;
        }

        let batch_active = self.batch_session_active.load(Ordering::Acquire);
        self.for_each_tracker(|track_name, tracker| {
            let reset_ok = if batch_active && tracker.base_mut().has_open_snapshot() {
                true
            } else {
                self.run_tracker_step(track_name, "reset_batch", || {
                    tracker.reset_batch();
                    Ok(())
                })
            };
            reset_ok
                && self.run_tracker_step(track_name, "on_persist", || {
                    tracker.on_persist(block, snapshot, application_executed_list);
                    Ok(())
                })
        });
    }
}

impl CommittedHandler for TokensTracker {
    fn needs_runtime_block_cache_on_commit(&self) -> bool {
        false
    }

    fn blockchain_committed_handler(&self, system: Option<&NeoSystem>, _block: &Block) {
        if self.active_system(system).is_none() {
            return;
        }
        if self.batch_session_active.load(Ordering::Acquire) {
            return;
        }

        self.for_each_tracker(|track_name, tracker| {
            self.run_tracker_step(track_name, "commit", || tracker.commit())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::UnhandledExceptionPolicy;

    fn tracker_with_policy(exception_policy: UnhandledExceptionPolicy) -> TokensTracker {
        TokensTracker {
            settings: TokensTrackerSettings {
                exception_policy,
                ..TokensTrackerSettings::default()
            },
            trackers: RwLock::new(Vec::new()),
            disabled: AtomicBool::new(false),
            batch_session_active: AtomicBool::new(false),
        }
    }

    #[test]
    fn result_action_disables_tracker_when_commit_error_stops_plugin() {
        let tracker = tracker_with_policy(UnhandledExceptionPolicy::StopPlugin);

        let should_continue = tracker.run_tracker_step("test", "commit", || {
            Err("injected commit failure".to_string())
        });

        assert!(!should_continue);
        assert!(tracker.disabled.load(Ordering::Relaxed));
    }

    #[test]
    fn result_action_keeps_tracker_enabled_when_commit_error_continues() {
        let tracker = tracker_with_policy(UnhandledExceptionPolicy::Continue);

        let should_continue = tracker.run_tracker_step("test", "commit", || {
            Err("injected commit failure".to_string())
        });

        assert!(should_continue);
        assert!(!tracker.disabled.load(Ordering::Relaxed));
    }
}
