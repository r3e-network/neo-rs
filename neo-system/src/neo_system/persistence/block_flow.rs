use super::snapshot_store::SystemSnapshotStore;
use super::write_back::EmptyBlockProfileGuard;
use super::*;

impl NeoSystem {
    /// Persists a block through the configured execution and commit pipeline.
    pub fn persist_block(&self, block: Block) -> Result<(), String> {
        self.persist_block_internal(block, true, self.execution_mode(), false)
            .map(|_| ())
    }

    /// Persists a block with an explicitly selected execution engine.
    pub fn persist_block_with_execution_mode(
        &self,
        block: Block,
        execution_mode: ExecutionMode,
    ) -> Result<(), String> {
        self.persist_block_internal(block, true, execution_mode, false)
            .map(|_| ())
    }

    /// Persists a block and returns the actual native and transaction execution receipts.
    pub fn persist_block_with_receipts(
        &self,
        block: Block,
    ) -> Result<Vec<ApplicationExecuted>, String> {
        self.persist_block_internal(block, true, self.execution_mode(), true)
    }

    /// Persists with receipts and an explicitly selected execution engine.
    pub fn persist_block_with_receipts_and_execution_mode(
        &self,
        block: Block,
        execution_mode: ExecutionMode,
    ) -> Result<Vec<ApplicationExecuted>, String> {
        self.persist_block_internal(block, true, execution_mode, true)
    }

    /// Verifies a block taken from an offline source (an `.acc` archive, a NeoFS
    /// container) before an import persists it.
    ///
    /// Such a block never went through the P2P block pipeline, and the file it
    /// came from is only as trustworthy as the channel that delivered it. It
    /// therefore gets the acceptance check of a peer-sent block
    /// (`neo_ledger::verify_block`): body integrity, then the header against its
    /// predecessor, including the validator signature. C# runs the same check
    /// when it loads block archives.
    ///
    /// `parent` is the verified header of the predecessor when that block is not
    /// in the store yet, which is the case for every block of a write-back run
    /// after the first; `None` resolves the predecessor from the store.
    ///
    /// # Errors
    ///
    /// Returns the failing rule if the block does not verify. Nothing is
    /// persisted or poisoned either way.
    pub fn verify_imported_block(
        &self,
        parent: Option<&neo_protocol::payloads::Header>,
        block: &neo_protocol::payloads::Block,
    ) -> Result<(), String> {
        let index = block.index();
        neo_ledger::verify_block_integrity(block).map_err(|error| {
            format!("imported block {index} failed the body integrity check: {error}")
        })?;
        let store_cache = self.store_cache();
        let settings = self.settings();
        let verified = match parent {
            Some(parent) => {
                neo_ledger::verify_header_after(parent, &block.header, settings, &store_cache)
            }
            None => neo_ledger::verify_header(&block.header, settings, &store_cache),
        };
        if verified {
            Ok(())
        } else {
            Err(format!(
                "imported block {index} failed header verification: it is not signed by the validators of the chain"
            ))
        }
    }

    /// Persists an imported block without retaining it in online runtime caches.
    ///
    /// The block is persisted as given: nothing is verified here, which is what
    /// a validator needs for a block it is about to sign back. A block that came
    /// from an untrusted source must go through [`Self::verify_imported_block`]
    /// first.
    pub fn persist_block_without_runtime_cache(
        &self,
        block: neo_protocol::payloads::Block,
    ) -> CoreResult<Vec<ApplicationExecuted>> {
        self.persist_block_without_runtime_cache_with_execution_mode(block, self.execution_mode())
    }

    /// Persists an imported block with an explicitly selected execution engine.
    pub fn persist_block_without_runtime_cache_with_execution_mode(
        &self,
        block: neo_protocol::payloads::Block,
        execution_mode: ExecutionMode,
    ) -> CoreResult<Vec<ApplicationExecuted>> {
        self.persist_block_internal(Block::from(&block), false, execution_mode, true)
            .map_err(CoreError::system)
    }

    /// Maximum number of logical blocks retained by one empty-block write-back cache.
    pub const MAX_EMPTY_BLOCK_WRITE_BACK_BLOCKS: usize = 4096;

    /// Persists a bounded run of transaction-free blocks through the canonical pipeline.
    ///
    /// Logical state, receipts and state roots are produced for every height, while
    /// physical writes are coalesced into one atomic store transaction. Any error
    /// requires discarding this `NeoSystem`: committed callbacks from earlier logical
    /// blocks may already have advanced process-local state even though the batch's
    /// physical transaction was not committed.
    ///
    /// This method enforces that requirement itself instead of leaving it to callers.
    /// Once a batch has started, the first failure poisons this instance: the
    /// process-local tip, state root and callback state may be ahead of durable
    /// storage, so every later persistence call (including this one) is rejected with
    /// a poison error until the instance is dropped and storage is reopened.
    pub fn persist_consecutive_empty_blocks_without_runtime_cache(
        &self,
        mut blocks: Vec<neo_protocol::payloads::Block>,
    ) -> Result<Vec<Vec<ApplicationExecuted>>, String> {
        self.ensure_persistence_live()?;
        if !(2..=Self::MAX_EMPTY_BLOCK_WRITE_BACK_BLOCKS).contains(&blocks.len()) {
            return Err(format!(
                "empty-block write-back requires 2..={} blocks",
                Self::MAX_EMPTY_BLOCK_WRITE_BACK_BLOCKS
            ));
        }
        if blocks.iter().any(|block| !block.transactions.is_empty()) {
            return Err("empty-block write-back rejected a transaction-bearing block".to_string());
        }
        let mut previous: Option<(u32, neo_primitives::UInt256)> = None;
        for block in &mut blocks {
            if let Some((previous_index, previous_hash)) = previous
                && (block.index() != previous_index + 1 || block.prev_hash() != &previous_hash)
            {
                return Err("empty-block write-back requires contiguous block hashes".to_string());
            }
            previous = Some((block.index(), block.hash()));
        }

        let commit_profiler = self
            .execution_stats
            .profiling_enabled
            .load(Ordering::Relaxed)
            .then(|| Arc::clone(&self.execution_stats) as Arc<dyn StoreCommitProfiler>);
        let store =
            SystemSnapshotStore::for_empty_block_batch(self.store(), commit_profiler, blocks.len());
        let execution_mode = self.execution_mode();
        // Every step below may advance process-local state before the batch's
        // physical commit, so any failure must poison this instance.
        let result = (|| {
            let mut executions = Vec::with_capacity(blocks.len());
            for block in blocks {
                executions.push(self.persist_block_with_store(
                    Block::from(&block),
                    false,
                    execution_mode,
                    &store,
                    true,
                )?);
            }
            store.finish_empty_block_batch()?;
            Ok(executions)
        })();
        if result.is_err() {
            self.poison_persistence();
        }
        result
    }

    fn persist_block_internal(
        &self,
        block: Block,
        update_runtime_cache: bool,
        execution_mode: ExecutionMode,
        capture_receipts: bool,
    ) -> Result<Vec<ApplicationExecuted>, String> {
        self.ensure_persistence_live()?;
        let commit_profiler = self
            .execution_stats
            .profiling_enabled
            .load(Ordering::Relaxed)
            .then(|| Arc::clone(&self.execution_stats) as Arc<dyn StoreCommitProfiler>);
        let store = SystemSnapshotStore::new(self.store(), commit_profiler);
        self.persist_block_with_store(
            block,
            update_runtime_cache,
            execution_mode,
            &store,
            capture_receipts,
        )
    }

    fn persist_block_with_store(
        &self,
        block: Block,
        update_runtime_cache: bool,
        execution_mode: ExecutionMode,
        store: &SystemSnapshotStore,
        capture_receipts: bool,
    ) -> Result<Vec<ApplicationExecuted>, String> {
        let context = self.context();
        let recorder = Arc::new(ExecutionRecorder::with_event_stream(context.event_stream()));
        let engines = SystemEngineFactory {
            settings: context.settings(),
            native_services: self.native_services.clone(),
            native_method_cache: self.native_method_cache_handle(),
            recorder: Arc::clone(&recorder),
            execution_mode,
            stats: Arc::clone(&self.execution_stats),
            payload_block: std::sync::OnceLock::new(),
        };
        let runtime_cache = SystemRuntimeCache {
            context: Arc::clone(&context),
        };
        let evidence = SystemEvidenceSink {
            context: Arc::clone(&context),
        };
        let participants = self.commit_participants(Arc::clone(&recorder))?;
        let options = PersistOptions {
            fast_sync: context.is_fast_sync_mode(),
            update_runtime_cache,
        };
        let needs_executed = capture_receipts
            || recorder.has_event_subscribers()
            || participants.iter().any(|p| {
                (!options.fast_sync || p.run_during_fast_sync()) && p.needs_execution_receipts()
            });
        recorder.set_materialize_executed(needs_executed);

        let profiler = self
            .execution_stats
            .profiling_enabled
            .load(Ordering::Relaxed)
            .then_some(self.execution_stats.as_ref() as &dyn PersistenceProfiler);
        let _empty_block_profile =
            profiler.map(|_| EmptyBlockProfileGuard::new(block.transactions.is_empty()));
        let parallel_loop = self
            .is_parallel_execution_enabled()
            .then(|| super::super::ParallelTransactionLoop::new(Arc::clone(&self.execution_stats)));
        neo_ledger::persist_block_with_loop_strategy(
            block,
            store,
            &engines,
            &runtime_cache,
            &evidence,
            &participants,
            &options,
            profiler,
            parallel_loop
                .as_ref()
                .map(|scheduler| scheduler as &dyn TransactionLoopStrategy),
        )
        .map_err(|error| {
            // C# v3.11.2 rethrows `UnknownHardforkException` out of
            // `Blockchain.Persist`, halting the node. Poison this instance so
            // later persistence calls fail fast instead of following a chain
            // this build cannot represent.
            if error.is_unknown_hardfork_fault() {
                tracing::error!("unknown hardfork fault halts block persistence: {error}");
                self.poison_persistence();
            }
            error.to_string()
        })?;
        Ok(if capture_receipts {
            recorder.take_executions()
        } else {
            Vec::new()
        })
    }

    fn commit_participants(
        &self,
        recorder: Arc<ExecutionRecorder>,
    ) -> Result<Vec<Arc<dyn CommitParticipant>>, String> {
        let system = self
            .self_ref
            .lock()
            .upgrade()
            .ok_or_else(|| "NeoSystem is not available for block persistence".to_string())?;
        let context = self.context();
        let committing = { context.committing_handlers.read().clone() };
        let committed = { context.committed_handlers.read().clone() };
        let mut participants = Vec::with_capacity(committing.len() + committed.len());

        for handler in committing {
            let run_during_fast_sync = handler.run_during_fast_sync();
            let needs_execution_receipts = handler.needs_execution_receipts();
            let system_for_commit = Arc::clone(&system);
            let system_for_rollback = Arc::clone(&system);
            let rollback_handler = Arc::clone(&handler);
            let recorder_for_commit = Arc::clone(&recorder);
            let participant = HandlerParticipantBridge::new(
                move |stage| {
                    let executed = recorder_for_commit.snapshot_shared();
                    handler
                        .try_blockchain_committing_handler(
                            system_for_commit.as_ref(),
                            stage.block,
                            stage.snapshot,
                            &executed,
                        )
                        .map_err(|error| error.to_string())
                },
                |_| {},
            )
            .with_rollback(move |stage| {
                if let Err(error) = rollback_handler.blockchain_rollback_handler(
                    system_for_rollback.as_ref(),
                    stage.block,
                    stage.snapshot,
                ) {
                    tracing::warn!(
                        target: "neo::persistence",
                        index = stage.block.index(),
                        %error,
                        "commit participant rollback failed"
                    );
                }
            })
            .with_fast_sync(run_during_fast_sync)
            .with_needs_execution_receipts(needs_execution_receipts);
            participants.push(Arc::new(participant) as Arc<dyn CommitParticipant>);
        }

        for handler in committed {
            let system_for_commit = Arc::clone(&system);
            let participant = HandlerParticipantBridge::new(
                |_| Ok(()),
                move |commit| {
                    handler.blockchain_committed_handler(system_for_commit.as_ref(), commit.block);
                },
            )
            .with_needs_execution_receipts(false);
            participants.push(Arc::new(participant) as Arc<dyn CommitParticipant>);
        }

        Ok(participants)
    }
}

/// Attaches or detaches the state-root timing sink that feeds MPT stage timings
/// into [`ExecutionStats`].
///
/// Observation only: the sink copies durations the commit pipeline already
/// measured and the statistics only record them while profiling is enabled.
/// Installing or removing it cannot change an execution result, consensus
/// decision, or commit ordering.
pub(crate) fn install_state_root_profile_sink(
    handlers: &crate::state_service::StateServiceCommitHandlers,
    stats: &Arc<ExecutionStats>,
    enabled: bool,
) {
    if !enabled {
        handlers.set_profile_sink(None);
        return;
    }
    let stats = Arc::clone(stats);
    let sink: crate::state_service::StateRootProfileSink = Arc::new(move |profile| {
        stats.record_state_root_profile(profile.change_extraction, profile.mpt, profile.mpt_detail);
    });
    handlers.set_profile_sink(Some(sink));
}
