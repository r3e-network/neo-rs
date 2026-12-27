//! TokensTracker runtime.
//!
//! Provides balance/transfer indexing for NEP-17/NEP-11 standards. This struct is
//! registered as a committing/committed handler to process block events.

use super::coverage::Indexes;
use super::settings::TokensTrackerSettings;
use super::trackers::nep_11::Nep11Tracker;
use super::trackers::nep_17::Nep17Tracker;
use super::trackers::tracker_base::Tracker;
use neo_execution::ledger::ApplicationExecuted;
use neo_primitives::{UInt256, UnhandledExceptionPolicy, panic_message};
use neo_protocol::payloads::Block;
use neo_storage::persistence::{PersistenceDataCache, Store};
use neo_system::NeoSystem;
use neo_system::events::handlers::{CommittedHandler, CommittingHandler, CoreResult};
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
    pub(super) indexes: Indexes,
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

// NEP-11 and NEP-17 use separate transactions in the same database. A
// reader must see the new shared cursor only in the final successful write.
// This also preserves the per-tracker failure policy and commit hooks.
fn commit_tracker(tracker: &mut dyn Tracker, publish: bool) -> Result<(), String> {
    tracker.base_mut().publish_watermark = publish;
    tracker.commit()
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
    /// Open the node's actual index. Distinguish a new DB from an older
    /// nonempty DB without cursors. Never use a worker's private delta store
    /// for this check, as each such store covers only one replay range.
    pub fn open(
        settings: TokensTrackerSettings,
        db: Arc<dyn Store>,
        neo_system: Arc<NeoSystem>,
    ) -> Result<Self, String> {
        let mut indexes = Indexes::configured(&settings);
        indexes.started_empty = db
            .try_snapshot()
            .map_err(|e| e.to_string())?
            .seek_limited_bytes(
                None,
                None,
                neo_storage::persistence::SeekDirection::Forward,
                1,
            )
            .is_empty();
        Ok(Self::with_indexes(settings, db, neo_system, indexes))
    }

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
        let indexes = Indexes::configured(&settings);
        Self::with_indexes(settings, db, neo_system, indexes)
    }

    fn with_indexes(
        settings: TokensTrackerSettings,
        db: Arc<dyn Store>,
        neo_system: Arc<NeoSystem>,
        indexes: Indexes,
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

        // The final writer differs between live and batched commits. It must
        // describe the whole group, not just its own token standard.
        for tracker in &mut trackers {
            tracker.base_mut().indexes = Some(indexes);
        }
        Self {
            settings,
            indexes,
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

    /// Drop all pending snapshots before clearing the store. A subsequent
    /// session flush must not republish data or heights from the discarded tail.
    pub(crate) fn reset_after_rollback(&self) {
        let mut trackers = self.trackers.write();
        self.batch_session_active.store(false, Ordering::Release);
        Self::discard_pending(&mut trackers);
        self.last_indexed_height.store(0, Ordering::Release);
        self.committing_failed_height.store(0, Ordering::Release);
    }

    fn discard_pending(trackers: &mut [Box<dyn Tracker>]) {
        for tracker in trackers {
            tracker.base_mut().reset_after_rollback();
        }
    }

    /// Begins a multi-block batch commit session so writes accumulate in one snapshot per tracker.
    pub fn begin_batch_session(&self) {
        self.batch_session_active.store(true, Ordering::Release);
    }

    /// Commits pending batched writes on every tracker while keeping batch mode active.
    pub fn flush_batch_session(&self) -> Result<(), String> {
        self.commit_pending(None)
    }

    fn commit_pending(&self, accepted: Option<(u32, UInt256)>) -> Result<(), String> {
        let mut first_err: Option<String> = None;
        let mut trackers = self.trackers.write();
        if accepted.is_some() && (self.is_disabled() || self.error_count() != 0) {
            Self::discard_pending(&mut trackers);
            return Err("token index is frozen after a previous tracker failure".into());
        }
        // Logical callbacks can precede the physical commit of an entire
        // write-back range. A failed range may have no per-block rollback.
        if let Some(expected) = accepted
            && trackers.iter_mut().any(|tracker| {
                let base = tracker.base_mut();
                base.has_open_snapshot() && base.indexed_tip() != Some(expected)
            })
        {
            Self::discard_pending(&mut trackers);
            return Err(format!(
                "pending token batch does not match the accepted tip at height {}",
                expected.0
            ));
        }
        let tip = trackers
            .first_mut()
            .and_then(|t| t.base_mut().indexed_tip());
        let complete = self.error_count() == 0
            && tip.is_some()
            && trackers.iter_mut().all(|t| {
                let base = t.base_mut();
                base.has_open_snapshot() && base.indexed_tip() == tip
            });
        let count = trackers.len();
        for (i, tracker) in trackers.iter_mut().enumerate() {
            let publish = complete && first_err.is_none() && i + 1 == count;
            if let Err(err) = commit_tracker(tracker.as_mut(), publish) {
                self.error_count.fetch_add(1, Ordering::Relaxed);
                first_err.get_or_insert(err);
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        if let Some((height, _)) = tip.filter(|_| complete) {
            self.record_indexed_height(height);
        }
        Ok(())
    }

    /// Commits pending batched writes on every tracker and exits batch mode.
    pub fn end_batch_session(&self) -> Result<(), String> {
        self.finish_batch(None)
    }

    pub(super) fn finish_batch(&self, accepted: Option<(u32, UInt256)>) -> Result<(), String> {
        let result = self.commit_pending(accepted);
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
        let count = trackers.len();
        for i in mode.order(count) {
            let tracker = &mut trackers[i];
            tracker.on_persist(block, snapshot, application_executed_list);
            if mode == BatchMode::Direct
                && let Err(err) =
                    commit_tracker(tracker.as_mut(), i + 1 == count && self.error_count() == 0)
            {
                self.error_count.fetch_add(1, Ordering::Relaxed);
                // Later trackers were opened up front and have not been indexed.
                for pending in &mut trackers[i..] {
                    pending.base_mut().discard_batch();
                }
                return Err(err);
            }
        }
        if mode == BatchMode::Direct && count != 0 && self.error_count() == 0 {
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
                    // never commits partial rows or advances the shared checkpoint.
                    trackers[i].base_mut().discard_batch();
                }
            }
            if !keep_going {
                break;
            }
        }
    }

    fn blockchain_rollback_handler(
        &self,
        system: Option<&NeoSystem>,
        block: &Block,
        _snapshot: &PersistenceDataCache,
    ) -> CoreResult<()> {
        if system.is_none_or(|system| system.settings().network != self.settings.network) {
            return Ok(());
        }
        let mut trackers = self.trackers.write();
        // A rejected block can already have staged rows. A tracker snapshot
        // covers the entire unflushed batch and has no per-block savepoints.
        // Drop all standards together, retaining the last committed cursor.
        if trackers.iter_mut().any(|tracker| {
            let base = tracker.base_mut();
            base.has_open_snapshot()
                && base
                    .indexed_tip()
                    .is_some_and(|(height, _)| height >= block.index())
        }) {
            Self::discard_pending(&mut trackers);
        }
        Ok(())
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
        // Keep indexing other trackers after a local failure, but freeze
        // coverage at the last complete block. A later block cannot repair
        // the missing transfers, including after a service restart.
        let mut all_ok = !committing_failed
            && self.error_count() == 0
            && !trackers.is_empty()
            && trackers.iter_mut().all(|tracker| {
                let base = tracker.base_mut();
                base.has_open_snapshot()
                    && base.indexed_tip() == Some((block.index(), block.hash()))
            });
        for i in BatchMode::Live.order(trackers.len()) {
            let before = self.error_count.load(Ordering::Relaxed);
            self.run_tracker_step(
                trackers[i].as_mut(),
                "commit",
                UnhandledExceptionPolicy::Continue,
                |tracker| commit_tracker(tracker, all_ok && i == 0),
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
            if matches!(self.failure, "put" | "delete") {
                self.base.reject_row_for_test(self.failure == "delete");
            }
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
    async fn rollback_discards_unflushed_transfer_batch_and_its_height() {
        use crate::tokens_tracker::TokensTrackerService;
        use neo_primitives::UInt160;

        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let config = TokensTrackerSettings {
            network: system.settings().network,
            enabled_trackers: vec!["NEP-17".into()],
            ..Default::default()
        };
        let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let runtime = Arc::new(TokensTracker::new(
            config.clone(),
            db.clone(),
            system.clone(),
        ));
        let service = TokensTrackerService::with_runtime(config, db.clone(), runtime.clone());
        service.begin_batch_session();
        {
            let mut trackers = runtime.trackers.write();
            let base = trackers[0].base_mut();
            let mut block = Block::new();
            block.header.set_index(42);
            base.reset_batch();
            base.begin_block(&block);
            let account = UInt160::from([7; 20]);
            base.put(0x42, &account, &account).unwrap();
        }
        service.reset_store_after_rollback().unwrap();
        service.end_batch_session().unwrap();
        assert_eq!(service.last_indexed_height(), None);
        assert_eq!(TrackerBase::load_persisted_height(db.as_ref()), None);
        assert!(
            db.snapshot()
                .seek_limited_bytes(None, None, neo_storage::SeekDirection::Forward, 1,)
                .is_empty()
        );
        system.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn finishing_a_batch_accepts_only_the_committed_ledger_tip() {
        use crate::tokens_tracker::TokensTrackerService;

        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let view = system.try_read_snapshot().unwrap();
        let network = system.settings().network;
        let config = TokensTrackerSettings {
            network,
            enabled_trackers: vec!["NEP-11".into(), "NEP-17".into()],
            ..Default::default()
        };
        let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let runtime = Arc::new(TokensTracker::new(
            config.clone(),
            db.clone(),
            system.clone(),
        ));
        let service = TokensTrackerService::with_runtime(config, db, runtime.clone());
        let cursor = || service.try_persisted_checkpoint().unwrap().unwrap();
        let mut first = Block::new();
        first.header.set_index(1);
        runtime
            .index_block_direct(&first, view.data_cache(), &[])
            .unwrap();
        let mut next = Block::new();
        next.header.set_index(2);
        next.header.set_prev_hash(first.hash());
        for height in [1, 2] {
            service.begin_batch_session();
            runtime
                .index_block_direct(&next, view.data_cache(), &[])
                .unwrap();
            assert!(service.end_batch_session_at(height, first.hash()).is_err());
            assert!(!runtime.batch_session_active.load(Ordering::Acquire));
            service.flush_batch_session().unwrap();
            assert!(cursor().verifies(network, 1, first.hash()));
        }
        // A failed ledger participant can also abort before the final check.
        service.begin_batch_session();
        runtime
            .index_block_direct(&next, view.data_cache(), &[])
            .unwrap();
        runtime
            .blockchain_rollback_handler(Some(&system), &next, view.data_cache())
            .unwrap();
        service.end_batch_session().unwrap();
        assert!(cursor().verifies(network, 1, first.hash()));
        service.begin_batch_session();
        runtime
            .index_block_direct(&next, view.data_cache(), &[])
            .unwrap();
        service.end_batch_session_at(2, next.hash()).unwrap();
        assert!(cursor().verifies(network, 2, next.hash()));
        drop(view);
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn shared_cursor_only_reports_complete_two_tracker_commits() {
        use UnhandledExceptionPolicy::Continue;
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let view = system.try_read_snapshot().unwrap();
        for mode in [BatchMode::Live, BatchMode::Direct, BatchMode::Accumulating] {
            for failures in [
                ["none", "none"],
                ["none", "commit"],
                ["commit", "none"],
                ["none", "put"],
                ["put", "none"],
                ["none", "delete"],
                ["delete", "none"],
                ["none", "persist"],
                ["persist", "none"],
            ] {
                if mode != BatchMode::Live && failures.contains(&"persist") {
                    continue;
                }
                let (runtime, _) = probes(&system, Continue, failures);
                let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
                for tracker in runtime.trackers.write().iter_mut() {
                    tracker.base_mut().db = Arc::clone(&db);
                }
                let mut block = Block::new();
                block.header.set_index(13);
                let complete = failures == ["none", "none"];
                if mode == BatchMode::Live {
                    runtime.blockchain_committing_handler(
                        Some(&system),
                        &block,
                        view.data_cache(),
                        &[],
                    );
                    runtime.blockchain_committed_handler(Some(&system), &block);
                } else if mode == BatchMode::Direct {
                    assert_eq!(
                        runtime
                            .index_block_direct(&block, view.data_cache(), &[])
                            .is_ok(),
                        complete
                    );
                } else {
                    runtime.begin_batch_session();
                    runtime
                        .index_block_direct(&block, view.data_cache(), &[])
                        .unwrap();
                    assert_eq!(runtime.end_batch_session().is_ok(), complete);
                }
                assert_eq!(runtime.last_indexed_height(), complete.then_some(13));
                let mut binding = system.settings().network.to_be_bytes().to_vec();
                binding.extend_from_slice(&block.index().to_be_bytes());
                binding.extend_from_slice(block.hash().as_byte_slice());
                assert_eq!(
                    db.try_snapshot().unwrap().try_get_bytes(&[0xfd]),
                    complete.then_some(binding)
                );
                assert_eq!(
                    TrackerBase::load_persisted_height(db.as_ref()),
                    complete.then_some(13),
                    "failure {failures:?}, live {} direct {}",
                    mode == BatchMode::Live,
                    mode == BatchMode::Direct,
                );
                if !complete {
                    assert!(runtime.finish_batch(Some((13, block.hash()))).is_err());
                    assert_eq!(TrackerBase::load_persisted_height(db.as_ref()), None);
                }
            }
        }
        drop(view);
        system.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn later_live_success_cannot_hide_an_indexing_gap_on_restart() {
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).unwrap();
        let view = system.try_read_snapshot().unwrap();
        for (failure, failed_tracker) in [("commit", 0), ("put", 1), ("delete", 0)] {
            let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
            let (runtime, calls) = probes(
                &system,
                UnhandledExceptionPolicy::Continue,
                ["none", "none"],
            );
            for height in 1..=3 {
                let mut block = Block::new();
                block.header.set_index(height);
                for (i, t) in runtime.trackers.write().iter_mut().enumerate() {
                    *t = Box::new(Probe {
                        base: TrackerBase::new(db.clone(), 1, false, system.clone()),
                        failure: if height == 2 && i == failed_tracker {
                            failure
                        } else {
                            "none"
                        },
                        calls: calls.clone(),
                    });
                }
                runtime.blockchain_committing_handler(
                    Some(&system),
                    &block,
                    view.data_cache(),
                    &[],
                );
                runtime.blockchain_committed_handler(Some(&system), &block);
            }
            assert_eq!(calls.load(Ordering::Relaxed), 12);
            assert_eq!(runtime.error_count(), 1);
            assert_eq!(runtime.last_indexed_height(), Some(1));
            assert_eq!(TrackerBase::load_persisted_height(db.as_ref()), Some(1));
            let mut first = Block::new();
            first.header.set_index(1);
            let cursor =
                crate::tokens_tracker::TrackerCheckpoint::load(db.try_snapshot().unwrap().as_ref())
                    .unwrap()
                    .unwrap();
            assert!(cursor.verifies(system.settings().network, 1, first.hash()));
        }
        drop(view);
        system.shutdown().await.unwrap();
    }

    fn commit_empty_block(
        mode: BatchMode,
        runtime: &TokensTracker,
        system: &NeoSystem,
        snapshot: &PersistenceDataCache,
        block: &Block,
    ) -> Result<(), String> {
        match mode {
            BatchMode::Live => {
                runtime.blockchain_committing_handler(Some(system), block, snapshot, &[]);
                runtime.blockchain_committed_handler(Some(system), block);
                // Live failures go to error_count instead of the caller.
                Ok(())
            }
            BatchMode::Direct => runtime.index_block_direct(block, snapshot, &[]),
            BatchMode::Accumulating => {
                runtime.begin_batch_session();
                runtime.index_block_direct(block, snapshot, &[])?;
                runtime.finish_batch(Some((block.index(), block.hash())))
            }
        }
    }

    fn coverage_settings(network: u32, standards: &[&str], history: bool) -> TokensTrackerSettings {
        TokensTrackerSettings {
            network,
            enabled_trackers: standards.iter().map(|s| (*s).to_owned()).collect(),
            track_history: history,
            exception_policy: UnhandledExceptionPolicy::Continue,
            ..Default::default()
        }
    }

    #[test]
    fn coverage_accepts_a_legacy_height_without_inventing_a_binding() {
        use crate::tokens_tracker::{TokensTrackerService, TrackerCheckpoint};
        use neo_storage::persistence::WriteStore;

        let mut db = MemoryStore::new();
        db.put(vec![0xfc], 9u32.to_be_bytes().to_vec()).unwrap();
        let settings = coverage_settings(
            ProtocolSettings::testnet().network,
            &["NEP-17", "NEP-11"],
            true,
        );
        let service = TokensTrackerService::new(settings, Arc::new(db));
        assert_eq!(
            service.try_required_checkpoint(),
            Ok(Some(TrackerCheckpoint {
                height: 9,
                binding: None
            }))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn coverage_gaps_survive_reopening_and_later_full_commits() {
        use crate::tokens_tracker::{TokensTrackerService, TrackerCheckpoint};
        use neo_storage::SeekDirection;

        let mut protocol = ProtocolSettings::testnet();
        protocol.seed_list.clear();
        let network = protocol.network;
        let system = crate::test_support::test_system_with(protocol);
        let view = system.try_read_snapshot().unwrap();
        let both = ["NEP-17", "NEP-11"];
        let full = coverage_settings(network, &both, true);
        for mode in [BatchMode::Live, BatchMode::Direct, BatchMode::Accumulating] {
            for (enabled, history) in [
                (&both[..1], true),
                (&both[1..], true),
                (&both[..1], false),
                (&both[1..], false),
                (&both[..], false),
            ] {
                let partial = coverage_settings(network, enabled, history);
                let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
                let reopen = |settings: &TokensTrackerSettings| {
                    TokensTrackerService::new(settings.clone(), db.clone())
                        .try_required_checkpoint()
                };
                let mut previous = Block::new().hash();
                // The same restricted configuration can reopen at height 2 and continue.
                // Force a full writer at 4, even though normal startup would now refuse it.
                for (height, settings) in [(1, &full), (2, &partial), (3, &partial), (4, &full)] {
                    let mut block = Block::new();
                    block.header.set_index(height);
                    block.header.set_prev_hash(previous);
                    let runtime = TokensTracker::new(settings.clone(), db.clone(), system.clone());
                    commit_empty_block(mode, &runtime, &system, view.data_cache(), &block).unwrap();
                    assert_eq!(runtime.error_count(), 0);
                    drop(runtime);
                    previous = block.hash();
                    let cursor = Some(TrackerCheckpoint {
                        height,
                        binding: Some((network, previous)),
                    });
                    assert_eq!(reopen(&partial), Ok(cursor));
                    if height == 1 {
                        assert_eq!(reopen(&full), Ok(cursor));
                        // Only the existing height and binding, no extra coverage rows.
                        let rows =
                            db.snapshot()
                                .seek_limited_bytes(None, None, SeekDirection::Forward, 3);
                        assert_eq!(rows.len(), 2);
                        continue;
                    }
                    assert!(reopen(&full).is_err());
                    for standard in both {
                        for require_history in [false, true] {
                            let required = coverage_settings(network, &[standard], require_history);
                            let actual = reopen(&required);
                            if enabled.contains(&standard) && (!require_history || history) {
                                assert_eq!(actual, Ok(cursor));
                            } else {
                                assert!(
                                    actual.is_err(),
                                    "{standard} history={require_history} at {height}"
                                );
                            }
                        }
                    }
                }
            }
        }
        drop(view);
        system.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn coverage_remembers_an_empty_start_across_a_partial_first_commit() {
        use crate::tokens_tracker::TokensTrackerService;
        use crate::tokens_tracker::checkpoint::UNFINISHED_START_KEY;
        use neo_primitives::UInt160;

        let system = crate::test_support::test_system();
        let view = system.try_read_snapshot().unwrap();
        let network = system.settings().network;
        let settings = coverage_settings(network, &["NEP-17", "NEP-11"], true);
        let mut first = Block::new();
        first.header.set_index(3);
        let mut next = Block::new();
        next.header.set_index(4);
        next.header.set_prev_hash(first.hash());
        for mode in [BatchMode::Live, BatchMode::Accumulating] {
            let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
            let open =
                || TokensTracker::open(settings.clone(), db.clone(), system.clone()).unwrap();
            let mut runtime = open();
            // Fail the final writer. The other standard has real, committed data.
            let last = usize::from(mode == BatchMode::Accumulating);
            runtime.trackers.get_mut()[last] = Box::new(Probe {
                base: TrackerBase::new(db.clone(), 1, false, system.clone()),
                failure: "commit",
                calls: Arc::new(AtomicUsize::new(0)),
            });
            if mode == BatchMode::Accumulating {
                runtime.begin_batch_session();
            }
            runtime.blockchain_committing_handler(Some(&system), &first, view.data_cache(), &[]);
            let account = UInt160::from([7; 20]);
            runtime.trackers.write()[1 - last]
                .base_mut()
                .put(0x42, &account, &account)
                .unwrap();
            runtime.blockchain_committed_handler(Some(&system), &first);
            if mode == BatchMode::Accumulating {
                assert!(runtime.end_batch_session().is_err());
            }
            assert_eq!(runtime.error_count(), 1);
            drop(runtime);
            let reader = TokensTrackerService::new(settings.clone(), db.clone());
            assert_eq!(reader.try_persisted_checkpoint(), Ok(None));
            assert_eq!(
                db.snapshot().try_get_bytes(UNFINISHED_START_KEY),
                Some(network.to_be_bytes().to_vec())
            );
            assert!(
                !db.snapshot()
                    .seek_limited_bytes(Some(&[0x42]), None, neo_storage::SeekDirection::Forward, 1)
                    .is_empty()
            );

            // An ordinary restart can advance the index, but cannot certify H0..3.
            let resumed = open();
            commit_empty_block(mode, &resumed, &system, view.data_cache(), &next).unwrap();
            drop(resumed);
            let checkpoint = reader.try_persisted_checkpoint().unwrap().unwrap();
            assert!(checkpoint.verifies(network, 4, next.hash()));
            assert!(!db.snapshot().has_record_bytes(UNFINISHED_START_KEY));
            let err = reader.try_required_checkpoint().unwrap_err();
            assert!(err.contains("NEP-17 balances at height 3"), "{err}");
        }
        drop(view);
        system.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn coverage_first_publish_clears_a_sibling_marker_and_leaves_legacy_rows_alone() {
        use crate::tokens_tracker::TokensTrackerService;
        use crate::tokens_tracker::checkpoint::UNFINISHED_START_KEY;
        use neo_primitives::UInt160;
        use neo_storage::persistence::WriteStore;

        let system = crate::test_support::test_system();
        let view = system.try_read_snapshot().unwrap();
        let network = system.settings().network;
        let settings = coverage_settings(network, &["NEP-17", "NEP-11"], true);
        for legacy in [false, true] {
            let mut db = MemoryStore::new();
            if legacy {
                db.put(vec![0x42], vec![1]).unwrap();
            }
            let db: Arc<dyn Store> = Arc::new(db);
            let runtime =
                TokensTracker::open(settings.clone(), db.clone(), system.clone()).unwrap();
            let mut block = Block::new();
            block.header.set_index(if legacy { 3 } else { 0 });
            runtime.blockchain_committing_handler(Some(&system), &block, view.data_cache(), &[]);
            let key = UInt160::from([9; 20]);
            runtime.trackers.write()[1]
                .base_mut()
                .put(0x42, &key, &key)
                .unwrap();
            runtime.blockchain_committed_handler(Some(&system), &block);
            assert_eq!(runtime.error_count(), 0);
            drop(runtime);
            assert!(!db.snapshot().has_record_bytes(UNFINISHED_START_KEY));
            let reader = TokensTrackerService::new(settings.clone(), db);
            let tip = reader.try_required_checkpoint().unwrap().unwrap();
            assert!(tip.verifies(network, block.index(), block.hash()));
        }
        drop(view);
        system.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn coverage_does_not_record_skipped_history_on_partial_failure() {
        use crate::tokens_tracker::TokensTrackerService;
        use neo_storage::SeekDirection;

        let mut protocol = ProtocolSettings::testnet();
        protocol.seed_list.clear();
        let config = coverage_settings(protocol.network, &["NEP-17", "NEP-11"], false);
        let system = crate::test_support::test_system_with(protocol);
        let view = system.try_read_snapshot().unwrap();
        let mut block = Block::new();
        block.header.set_index(1);
        for mode in [BatchMode::Live, BatchMode::Direct, BatchMode::Accumulating] {
            // Live and replay commit the two trackers in opposite orders.
            for (failed, failure) in [(0, "commit"), (1, "commit"), (0, "put"), (1, "put")] {
                let db: Arc<dyn Store> = Arc::new(MemoryStore::new());
                let mut runtime =
                    TokensTracker::open(config.clone(), db.clone(), system.clone()).unwrap();
                runtime.trackers.get_mut()[failed] = Box::new(Probe {
                    base: TrackerBase::new(db.clone(), 1, false, system.clone()),
                    failure,
                    calls: Arc::new(AtomicUsize::new(0)),
                });
                let result = commit_empty_block(mode, &runtime, &system, view.data_cache(), &block);
                assert_eq!(result.is_err(), mode != BatchMode::Live);
                assert_eq!(runtime.error_count(), 1);
                assert_eq!(runtime.last_indexed_height(), None);
                assert!(
                    db.snapshot()
                        .seek_limited_bytes(None, None, SeekDirection::Forward, 1)
                        .is_empty()
                );
                let mut full = config.clone();
                full.track_history = true;
                let reader = TokensTrackerService::new(full, db);
                assert_eq!(reader.try_required_checkpoint(), Ok(None));
            }
        }
        drop(view);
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
