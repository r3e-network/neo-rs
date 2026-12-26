//! TokensTracker runtime.
//!
//! Provides balance/transfer indexing for NEP-17/NEP-11 standards. This struct is
//! registered as a committing/committed handler to process block events.

use super::settings::TokensTrackerSettings;
use super::trackers::nep_11::Nep11Tracker;
use super::trackers::nep_17::Nep17Tracker;
use super::trackers::tracker_base::Tracker;
use neo_execution::ledger::ApplicationExecuted;
use neo_primitives::{UnhandledExceptionPolicy, panic_message};
use neo_protocol::payloads::Block;
use neo_storage::persistence::{PersistenceDataCache, Store};
use neo_system::NeoSystem;
use neo_system::events::handlers::{CommittedHandler, CommittingHandler};
use parking_lot::RwLock;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    error_count: AtomicU64,
    last_indexed_height: AtomicU64,
    /// Encoded as `height + 1` when `blockchain_committing_handler` failed for
    /// a block, so `blockchain_committed_handler` will not advance
    /// `last_indexed_height` past that block.
    committing_failed_height: AtomicU64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchMode {
    Live,
    Direct,
    Accumulating,
}

impl BatchMode {
    // Live callbacks follow the v3.11.6 registration order (NEP-11 first).
    // Direct replay and offline batches use the existing NEP-17-first order.
    fn order(self, count: usize) -> impl Iterator<Item = usize> {
        (0..count).map(move |i| if self == Self::Live { count - 1 - i } else { i })
    }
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
            trackers.push(Box::new(Nep17Tracker::with_limits(
                Arc::clone(&db),
                settings.max_results,
                settings.track_history,
                settings.retention_blocks,
                settings.max_transfers_per_account,
                Arc::clone(&neo_system),
            )));
        }

        if settings.enabled_nep11() {
            trackers.push(Box::new(Nep11Tracker::with_limits(
                Arc::clone(&db),
                settings.max_results,
                settings.track_history,
                settings.retention_blocks,
                settings.max_transfers_per_account,
                Arc::clone(&neo_system),
            )));
        }

        Self {
            settings,
            trackers: RwLock::new(trackers),
            disabled: AtomicBool::new(false),
            batch_session_active: AtomicBool::new(false),
            error_count: AtomicU64::new(0),
            last_indexed_height: AtomicU64::new(0),
            committing_failed_height: AtomicU64::new(0),
        }
    }

    /// Returns `true` when the tracker disabled itself after an error/panic.
    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.disabled.load(Ordering::Acquire)
    }

    /// Returns the total count of tracker errors or panics observed since startup.
    #[must_use]
    pub fn error_count(&self) -> u64 {
        self.error_count.load(Ordering::Relaxed)
    }

    /// Returns the highest block height cleanly committed by this runtime, if any.
    #[must_use]
    pub fn last_indexed_height(&self) -> Option<u32> {
        let raw = self.last_indexed_height.load(Ordering::Acquire);
        raw.checked_sub(1).and_then(|h| u32::try_from(h).ok())
    }

    fn record_indexed_height(&self, height: u32) {
        self.last_indexed_height
            .fetch_max(u64::from(height) + 1, Ordering::AcqRel);
    }

    /// Resets in-memory height watermarks after an offline import rollback wipe.
    pub(crate) fn reset_indexed_height(&self) {
        self.last_indexed_height.store(0, Ordering::Release);
        self.committing_failed_height.store(0, Ordering::Release);
    }

    /// Begins a multi-block batch commit session so writes accumulate in one snapshot per tracker.
    pub fn begin_batch_session(&self) {
        self.batch_session_active.store(true, Ordering::Release);
    }

    /// Commits pending batched writes on every tracker while keeping batch mode active.
    pub fn flush_batch_session(&self) -> Result<(), String> {
        let mut first_err: Option<String> = None;
        let mut committed_height: Option<u32> = None;
        let mut trackers = self.trackers.write();
        for tracker in trackers.iter_mut() {
            let tracker_height = tracker.base_mut().indexed_height();
            match tracker.commit() {
                Ok(()) => {
                    if let Some(h) = tracker_height {
                        committed_height = Some(committed_height.map_or(h, |prev| prev.max(h)));
                    }
                }
                Err(err) if first_err.is_none() => {
                    first_err = Some(err);
                }
                Err(_) => {}
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        if let Some(height) = committed_height {
            self.record_indexed_height(height);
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
        let mode = if self.batch_session_active.load(Ordering::Acquire) {
            BatchMode::Accumulating
        } else {
            BatchMode::Direct
        };
        let mut trackers = self.trackers.write();
        Self::prepare_batches(&mut trackers, mode).map_err(|(_, message)| message)?;
        for i in mode.order(trackers.len()) {
            let tracker = &mut trackers[i];
            tracker.on_persist(block, snapshot, application_executed_list);
            if mode == BatchMode::Direct
                && let Err(err) = tracker.commit()
            {
                // Later trackers were opened up front and have not been indexed.
                for pending in &mut trackers[i..] {
                    pending.base_mut().discard_batch();
                }
                return Err(err);
            }
        }
        if mode == BatchMode::Direct {
            self.record_indexed_height(block.index());
        }
        Ok(())
    }

    /// Returns a reference to the settings.
    pub fn settings(&self) -> &TokensTrackerSettings {
        &self.settings
    }

    /// The committing system when it runs the tracked network and the tracker is enabled.
    fn active_system<'a>(&self, system: Option<&'a NeoSystem>) -> Option<&'a NeoSystem> {
        let system = system?;
        (system.settings().network == self.settings.network
            && !self.disabled.load(Ordering::Relaxed))
        .then_some(system)
    }

    // ResetBatch is a prerequisite for the whole block. Do not treat the
    // exception policy's permission to continue as a successful open.
    fn prepare_batches(
        trackers: &mut [Box<dyn Tracker>],
        mode: BatchMode,
    ) -> Result<(), (usize, String)> {
        // Only populated when opening a new offline batch, never for a live
        // block or while reusing an existing batch.
        let mut opened = Vec::new();
        for i in mode.order(trackers.len()) {
            let tracker = &mut trackers[i];
            if mode == BatchMode::Accumulating {
                if tracker.base_mut().has_open_snapshot() {
                    continue;
                }
                opened.push(i);
            }
            let reset = panic::catch_unwind(AssertUnwindSafe(|| tracker.try_reset_batch()))
                .unwrap_or_else(|payload| Err(panic_message(payload.as_ref(), "reset panic")));
            if let Err(err) = reset {
                if mode == BatchMode::Accumulating {
                    // Keep writes from earlier blocks in the same offline batch.
                    for index in opened {
                        trackers[index].base_mut().discard_batch();
                    }
                } else {
                    // Also discard any previous block that missed Committed.
                    for tracker in trackers {
                        tracker.base_mut().discard_batch();
                    }
                }
                return Err((i, err));
            }
        }
        Ok(())
    }

    // C# catches live OnPersist and Commit failures per tracker. ResetBatch
    // and the offline batch path retain the configured exception policy.
    fn run_tracker_step(
        &self,
        tracker: &mut dyn Tracker,
        action: &str,
        policy: UnhandledExceptionPolicy,
        f: impl FnOnce(&mut dyn Tracker) -> Result<(), String>,
    ) -> bool {
        let (outcome, message) = match panic::catch_unwind(AssertUnwindSafe(|| f(tracker))) {
            Ok(Ok(())) => return true,
            Ok(Err(err)) => ("failed", err),
            Err(payload) => ("panicked", panic_message(payload.as_ref(), "panic")),
        };
        self.handle_failure(tracker, action, policy, outcome, message)
    }

    fn handle_failure(
        &self,
        tracker: &dyn Tracker,
        action: &str,
        policy: UnhandledExceptionPolicy,
        outcome: &str,
        message: String,
    ) -> bool {
        self.error_count.fetch_add(1, Ordering::Relaxed);
        if policy != UnhandledExceptionPolicy::Ignore {
            error!(
                target: "neo::tokens_tracker",
                track = tracker.track_name(),
                action,
                error = message,
                "tokens tracker {outcome}"
            );
        }
        policy.apply(|| self.disabled.store(true, Ordering::Relaxed))
    }
}

impl CommittingHandler for TokensTracker {
    fn run_during_fast_sync(&self) -> bool {
        true
    }

    fn requires_ledger_writes_visible_in_snapshot(&self) -> bool {
        // Empty and simple-transfer fast paths emit only native transfers.
        // Those checks need a readable tip, but not the pending block's clock.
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

        let (mode, persist_policy) = if self.batch_session_active.load(Ordering::Acquire) {
            (BatchMode::Accumulating, self.settings.exception_policy)
        } else {
            (BatchMode::Live, UnhandledExceptionPolicy::Continue)
        };
        let mut trackers = self.trackers.write();
        if self.disabled.load(Ordering::Relaxed) {
            return;
        }
        if let Err((i, err)) = Self::prepare_batches(&mut trackers, mode) {
            self.committing_failed_height
                .store(u64::from(block.index()) + 1, Ordering::Release);
            self.handle_failure(
                trackers[i].as_ref(),
                "reset_batch",
                self.settings.exception_policy,
                "failed",
                err,
            );
            return;
        }
        for i in mode.order(trackers.len()) {
            let before = self.error_count.load(Ordering::Relaxed);
            let keep_going = self.run_tracker_step(
                trackers[i].as_mut(),
                "on_persist",
                persist_policy,
                |tracker| {
                    tracker.on_persist(block, snapshot, application_executed_list);
                    Ok(())
                },
            );
            if self.error_count.load(Ordering::Relaxed) != before {
                self.committing_failed_height
                    .store(u64::from(block.index()) + 1, Ordering::Release);
                if mode == BatchMode::Live {
                    // Discard the half-indexed snapshot so `blockchain_committed_handler`
                    // never commits partial balance/transfer rows or advances `[0xfc]`.
                    trackers[i].base_mut().discard_batch();
                }
            }
            if !keep_going {
                break;
            }
        }
    }
}

impl CommittedHandler for TokensTracker {
    fn needs_runtime_block_cache_on_commit(&self) -> bool {
        false
    }

    fn blockchain_committed_handler(&self, system: Option<&NeoSystem>, block: &Block) {
        if self.active_system(system).is_none() {
            return;
        }
        if self.batch_session_active.load(Ordering::Acquire) {
            return;
        }

        let mut trackers = self.trackers.write();
        if self.disabled.load(Ordering::Relaxed) {
            return;
        }
        let block_tag = u64::from(block.index()) + 1;
        let committing_failed = self
            .committing_failed_height
            .compare_exchange(block_tag, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        let mut all_ok = !committing_failed;
        for i in BatchMode::Live.order(trackers.len()) {
            let before = self.error_count.load(Ordering::Relaxed);
            self.run_tracker_step(
                trackers[i].as_mut(),
                "commit",
                UnhandledExceptionPolicy::Continue,
                |tracker| tracker.commit(),
            );
            if self.error_count.load(Ordering::Relaxed) != before {
                all_ok = false;
            }
        }
        if all_ok {
            self.record_indexed_height(block.index());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens_tracker::TrackerBase;
    use neo_protocol::ProtocolSettings;
    use neo_storage::persistence::providers::MemoryStore;
    use std::sync::atomic::AtomicUsize;

    struct Probe {
        base: TrackerBase,
        failure: &'static str,
        calls: Arc<AtomicUsize>,
    }

    impl Tracker for Probe {
        fn track_name(&self) -> &str {
            "probe"
        }

        fn base_mut(&mut self) -> &mut TrackerBase {
            &mut self.base
        }

        fn reset_batch(&mut self) {
            assert_ne!(self.failure, "reset");
            self.base.reset_batch();
        }

        fn index_block(
            &mut self,
            _block: Option<&Block>,
            _snapshot: &PersistenceDataCache,
            _executed_list: &[ApplicationExecuted],
        ) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            assert_ne!(self.failure, "persist");
        }

        fn commit(&mut self) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            assert_ne!(self.failure, "panic");
            if self.failure == "commit" {
                return Err("injected commit error".into());
            }
            self.base.commit().map_err(|err| err.to_string())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn reset_failure_runs_no_tracker_and_releases_uncommitted_views() {
        use UnhandledExceptionPolicy::{Continue, Ignore, Log, StopPlugin};

        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let snapshot = system.try_read_snapshot().unwrap();
        let block = Block::new();
        for failures in [["reset", "none"], ["none", "reset"]] {
            for policy in [Ignore, Continue, Log, StopPlugin] {
                let (runtime, calls) = probes(&system, policy, failures);
                // Model a preceding Committing without a matching Committed.
                for tracker in runtime.trackers.write().iter_mut() {
                    tracker.base_mut().reset_batch();
                }
                runtime.blockchain_committing_handler(
                    Some(&system),
                    &block,
                    snapshot.data_cache(),
                    &[],
                );
                assert_eq!(calls.load(Ordering::Relaxed), 0);
                assert_eq!(
                    runtime.disabled.load(Ordering::Relaxed),
                    policy == StopPlugin
                );
                for tracker in runtime.trackers.write().iter_mut() {
                    assert!(!tracker.base_mut().has_open_snapshot());
                }
            }
            for batch in [false, true] {
                let (runtime, calls) = probes(&system, Ignore, failures);
                if batch {
                    runtime.begin_batch_session();
                }
                assert!(
                    runtime
                        .index_block_direct(&block, snapshot.data_cache(), &[])
                        .is_err()
                );
                assert_eq!(calls.load(Ordering::Relaxed), 0);
                for tracker in runtime.trackers.write().iter_mut() {
                    assert!(!tracker.base_mut().has_open_snapshot());
                }
            }
        }
        drop(snapshot);
        system.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn reset_releases_previous_view_before_open_and_direct_commit_failure_cleans_up() {
        use neo_storage::persistence::StoreSnapshot;
        use std::sync::Weak;

        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let db = Arc::new(MemoryStore::new());
        let previous = parking_lot::Mutex::new(None::<Weak<dyn StoreSnapshot>>);
        db.on_new_snapshot(Box::new(move |_, snapshot| {
            let old = previous.lock().replace(Arc::downgrade(&snapshot));
            assert!(old.is_none_or(|view| view.upgrade().is_none()));
        }));
        let mut base = TrackerBase::new(db, 1, false, system.clone());
        base.reset_batch();
        base.reset_batch();
        base.try_reset_batch().unwrap();
        drop(base);

        let (runtime, calls) = probes(
            &system,
            UnhandledExceptionPolicy::Ignore,
            ["commit", "none"],
        );
        let err = runtime
            .index_block_direct(
                &Block::new(),
                system.try_read_snapshot().unwrap().data_cache(),
                &[],
            )
            .unwrap_err();
        assert!(err.contains("injected commit error"));
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        for tracker in runtime.trackers.write().iter_mut() {
            assert!(!tracker.base_mut().has_open_snapshot());
        }
        system.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn failed_batch_open_keeps_earlier_accumulated_writes() {
        use neo_primitives::UInt160;
        use neo_storage::persistence::SeekDirection;

        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let (runtime, calls) = probes(&system, UnhandledExceptionPolicy::Ignore, ["none", "reset"]);
        runtime.begin_batch_session();
        let db = {
            let mut trackers = runtime.trackers.write();
            let base = trackers[0].base_mut();
            base.reset_batch();
            let key = UInt160::from([7; 20]);
            base.put(0x42, &key, &key).unwrap();
            base.db.clone()
        };
        runtime.blockchain_committing_handler(
            Some(&system),
            &Block::new(),
            system.try_read_snapshot().unwrap().data_cache(),
            &[],
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        runtime.end_batch_session().unwrap();
        let stored = db.try_snapshot().unwrap().seek_limited_bytes(
            Some(&[0x42]),
            None,
            SeekDirection::Forward,
            2,
        );
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].1, [7; 20]);
        system.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn live_failures_are_local_to_one_tracker_and_reset_policy_still_applies() {
        use UnhandledExceptionPolicy::{Continue, StopPlugin};

        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let snapshot = system.try_read_snapshot().unwrap();
        for (policy, failure, disabled) in [
            (StopPlugin, "commit", false),
            (Continue, "commit", false),
            (StopPlugin, "persist", false),
            (StopPlugin, "panic", false),
            (StopPlugin, "reset", true),
            (Continue, "reset", false),
        ] {
            let (runtime, calls) = probes(&system, policy, ["none", failure]);
            for height in [1, 2] {
                let mut block = Block::new();
                block.header.set_index(height);
                runtime.blockchain_committing_handler(
                    Some(&system),
                    &block,
                    snapshot.data_cache(),
                    &[],
                );
                runtime.blockchain_committed_handler(Some(&system), &block);
            }
            assert_eq!(
                runtime.disabled.load(Ordering::Relaxed),
                disabled,
                "{failure}"
            );
            assert_eq!(
                calls.load(Ordering::Relaxed),
                // Committed still calls the no-op commit hooks on empty views.
                if disabled {
                    0
                } else if failure == "reset" {
                    4
                } else {
                    8
                },
                "{failure}"
            );
        }
        drop(snapshot);
        system.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn tracker_order_matches_live_registration_and_existing_batches() {
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let runtime = TokensTracker::new(
            TokensTrackerSettings {
                network: system.settings().network,
                enabled_trackers: vec!["NEP-11".into(), "NEP-17".into()],
                ..Default::default()
            },
            Arc::new(MemoryStore::new()),
            system.clone(),
        );
        let order = |mode: BatchMode| {
            let trackers = runtime.trackers.read();
            mode.order(trackers.len())
                .map(|i| trackers[i].track_name().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(order(BatchMode::Live), ["Nep11Tracker", "Nep17Tracker"]);
        assert_eq!(order(BatchMode::Direct), ["Nep17Tracker", "Nep11Tracker"]);
        assert_eq!(
            order(BatchMode::Accumulating),
            ["Nep17Tracker", "Nep11Tracker"]
        );
        system.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn batch_persist_panic_still_applies_stop_plugin() {
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let (runtime, calls) = probes(
            &system,
            UnhandledExceptionPolicy::StopPlugin,
            ["persist", "none"],
        );
        runtime.begin_batch_session();
        runtime.blockchain_committing_handler(
            Some(&system),
            &Block::new(),
            system.try_read_snapshot().unwrap().data_cache(),
            &[],
        );
        assert!(runtime.disabled.load(Ordering::Relaxed));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        system.shutdown().await.unwrap();
    }

    fn probes(
        system: &Arc<NeoSystem>,
        exception_policy: UnhandledExceptionPolicy,
        failures: [&'static str; 2],
    ) -> (TokensTracker, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut runtime = TokensTracker::new(
            TokensTrackerSettings {
                network: system.settings().network,
                exception_policy,
                ..Default::default()
            },
            Arc::new(MemoryStore::new()),
            system.clone(),
        );
        for failure in failures {
            runtime.trackers.get_mut().push(Box::new(Probe {
                base: TrackerBase::new(Arc::new(MemoryStore::new()), 1, false, system.clone()),
                failure,
                calls: calls.clone(),
            }));
        }
        (runtime, calls)
    }
}
