use super::*;
use crate::state_service::services::StateStoreService;

impl StateServiceCommitHandlers {
    /// Indicates whether this handler should run during fast sync.
    ///
    /// State root computation should run during fast sync to maintain
    /// state root history for verification.
    pub fn run_during_fast_sync(&self) -> bool {
        self.is_state_root_enabled()
    }

    /// State root computation consumes only snapshot trie updates, not
    /// per-transaction `ApplicationExecuted` receipts.
    pub fn needs_execution_receipts(&self) -> bool {
        false
    }

    /// Pre-commit hook: computes the state root from the snapshot before it is
    /// persisted to storage, then stages the local-root cursor.
    ///
    /// `context` is the runtime commit port; `None` retains the post-commit
    /// fallback for direct embedders without a system context.
    ///
    /// # Reference
    /// C# Neo StateService: Blockchain_Committing event handler
    pub fn blockchain_committing_handler(
        &self,
        context: Option<&dyn StateCommitContext>,
        block: &neo_protocol::payloads::Block,
        snapshot: &PersistenceDataCache,
        _application_executed_list: &[neo_execution::ledger::ApplicationExecuted],
    ) {
        if !self.is_state_root_enabled() {
            return;
        }

        let height = block.index();
        let retain_pending_changes =
            context.is_some_and(StateCommitContext::has_post_persist_subscribers);
        let has_validated_subscribers =
            context.is_some_and(StateCommitContext::has_validated_root_persisted_subscribers);
        if self.is_catchup_mpt_deferred() && !retain_pending_changes && !has_validated_subscribers {
            self.catchup_deferred_dirty.store(true, Ordering::Release);
            return;
        }
        if self.has_async_pipeline.load(Ordering::Acquire) {
            if let Err(err) = self.stage_async_committing_block(
                height,
                block.hash(),
                snapshot,
                retain_pending_changes,
            ) {
                error!(
                    target: "neo::state_service",
                    height,
                    %err,
                    "blockchain_committing: failed to stage async MPT changeset"
                );
            }
            return;
        }
        // Resolve the registered state store once: the same handle answers the
        // validated-root horizon probe and stages the local-root cursor.
        let state_store: Option<Result<Option<Arc<dyn StateStoreService>>, StateServiceError>> =
            context.map(StateCommitContext::state_store);
        let validated_horizon = state_store
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .and_then(|store| store.as_ref())
            .map(|store| store.validated_root_index_opt());
        let validated_store = state_store
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .and_then(|store| store.as_deref());

        match self
            .commit_block_with_options_and_horizon_root(
                height,
                snapshot,
                !block.transactions.is_empty(),
                retain_pending_changes,
                validated_horizon,
                validated_store,
            )
            .and_then(|root| match state_store.as_ref() {
                None => Ok(()),
                Some(Ok(store)) => self.stage_local_root_progress(store.as_ref(), snapshot, root),
                Some(Err(err)) => Err(err.clone()),
            }) {
            Ok(()) => {
                debug!(
                    target: "neo::state_service",
                    height,
                    "blockchain_committing: state root computed"
                );
            }
            Err(err) => {
                error!(
                    target: "neo::state_service",
                    height,
                    %err,
                    "blockchain_committing: failed to compute state root"
                );
            }
        }
    }

    /// Fallible committing hook for protocol-critical state root computation.
    ///
    /// Returns an error if state root computation fails, allowing the
    /// blockchain to handle the failure appropriately.
    pub fn try_blockchain_committing_handler(
        &self,
        context: Option<&dyn StateCommitContext>,
        block: &neo_protocol::payloads::Block,
        snapshot: &PersistenceDataCache,
        _application_executed_list: &[neo_execution::ledger::ApplicationExecuted],
    ) -> Result<(), StateServiceError> {
        if !self.is_state_root_enabled() {
            return Ok(());
        }
        let height = block.index();
        let retain_pending_changes =
            context.is_some_and(StateCommitContext::has_post_persist_subscribers);
        let has_validated_subscribers =
            context.is_some_and(StateCommitContext::has_validated_root_persisted_subscribers);
        if self.is_catchup_mpt_deferred() && !retain_pending_changes && !has_validated_subscribers {
            self.catchup_deferred_dirty.store(true, Ordering::Release);
            return Ok(());
        }
        if self.has_async_pipeline.load(Ordering::Acquire) {
            return self
                .stage_async_committing_block(
                    height,
                    block.hash(),
                    snapshot,
                    retain_pending_changes,
                )
                .map_err(|e| {
                    error!(
                        target: "neo::state_service",
                        height,
                        error = %e,
                        "try_blockchain_committing_handler: failed to stage async MPT changeset"
                    );
                    e
                });
        }
        // Resolve the registered state store once: the same handle answers the
        // validated-root horizon probe and stages the local-root cursor.
        let state_store: Option<Result<Option<Arc<dyn StateStoreService>>, StateServiceError>> =
            context.map(StateCommitContext::state_store);
        let validated_horizon = state_store
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .and_then(|store| store.as_ref())
            .map(|store| store.validated_root_index_opt());
        let validated_store = state_store
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .and_then(|store| store.as_deref());

        self.commit_block_with_options_and_horizon_root(
            height,
            snapshot,
            !block.transactions.is_empty(),
            retain_pending_changes,
            validated_horizon,
            validated_store,
        )
        .and_then(|root| match state_store.as_ref() {
            None => Ok(()),
            Some(Ok(store)) => self.stage_local_root_progress(store.as_ref(), snapshot, root),
            Some(Err(err)) => Err(err.clone()),
        })
        .map_err(|e| {
            error!(
                target: "neo::state_service",
                height,
                error = %e,
                "try_blockchain_committing_handler: state root computation failed"
            );
            e
        })
    }

    /// Rollback hook: discards the staged local-root marker and rolls back the
    /// incremental trie state after a failed participant vote or store commit.
    pub fn blockchain_rollback_handler(
        &self,
        context: Option<&dyn StateCommitContext>,
        block: &neo_protocol::payloads::Block,
        _snapshot: &PersistenceDataCache,
    ) -> Result<(), StateServiceError> {
        self.discard_staged_local_root(context, block.index());
        self.rollback()
    }

    /// Post-commit hook: persists the state root computed during the committing
    /// phase and emits notification events.
    ///
    /// # Reference
    /// C# Neo StateService: Blockchain_Committed event handler
    /// - Persists state root to storage
    /// - Emits ValidatedRootPersisted event
    pub fn blockchain_committed_handler(
        &self,
        context: Option<&dyn StateCommitContext>,
        block: &neo_protocol::payloads::Block,
    ) {
        if !self.is_state_root_enabled() {
            return;
        }

        let index = block.index();

        if self.is_catchup_mpt_deferred()
            && !context.is_some_and(|c| {
                c.has_post_persist_subscribers() || c.has_validated_root_persisted_subscribers()
            })
        {
            return;
        }

        if self.has_async_pipeline.load(Ordering::Acquire) {
            let work = self.pending_async_work.lock().take();
            if let Some(work) = work {
                let need_sync_root = context.is_some_and(|c| {
                    c.has_post_persist_subscribers() || c.has_validated_root_persisted_subscribers()
                }) || self.event_sink.is_some();
                let staged_in_batch = match self.submit_or_stage_async_work(work, !need_sync_root) {
                    Ok(staged) => staged,
                    Err(err) => {
                        error!(
                            target: "neo::state_service",
                            index,
                            %err,
                            "blockchain_committed: failed to submit async MPT work (0xf5 journal retained for recovery)"
                        );
                        return;
                    }
                };
                if need_sync_root && !staged_in_batch {
                    let pipeline = self.async_pipeline.lock().clone();
                    let Some(pipeline) = pipeline else {
                        return;
                    };
                    match pipeline.wait_until_height(index, std::time::Duration::from_secs(30)) {
                        Ok(root_hash) => {
                            let state_root = StateRoot::new_current(index, root_hash);
                            self.announce_validated_root(context, index, &state_root);
                            let changeset =
                                if self.has_pending_changes.swap(false, Ordering::AcqRel) {
                                    self.pending_changes.lock().take()
                                } else {
                                    None
                                };
                            if let Some(context) = context
                                && context.has_post_persist_subscribers()
                            {
                                context.publish_post_persist_commit(PostPersistCommit {
                                    index,
                                    block_hash: block.hash(),
                                    state_root: root_hash,
                                    block: Arc::new(block.clone()),
                                    changeset: changeset.unwrap_or_default(),
                                });
                            }
                        }
                        Err(err) => {
                            error!(
                                target: "neo::state_service",
                                index,
                                %err,
                                "blockchain_committed: timed out waiting for async MPT root for subscribers"
                            );
                        }
                    }
                }
            }
            return;
        }

        let durable_history = !context.is_some_and(StateCommitContext::is_fast_sync_mode);
        match self.persist_pending_state_root_with_durability(index, durable_history) {
            Ok(Some(state_root)) => {
                self.announce_validated_root(context, index, &state_root);
                // ExEx-style post-persist broadcast: everything the committed
                // block changed about the state, published once and only when
                // somebody listens. Best-effort by contract.
                let changeset = if self.has_pending_changes.swap(false, Ordering::AcqRel) {
                    self.pending_changes.lock().take()
                } else {
                    None
                };
                if let Some(context) = context
                    && context.has_post_persist_subscribers()
                {
                    context.publish_post_persist_commit(PostPersistCommit {
                        index,
                        block_hash: block.hash(),
                        state_root: state_root.root_hash,
                        block: Arc::new(block.clone()),
                        changeset: changeset.unwrap_or_default(),
                    });
                }
                debug!(
                    target: "neo::state_service",
                    index,
                    "blockchain_committed: state root persisted and announced"
                );
            }
            Ok(None) => {
                debug!(
                    target: "neo::state_service",
                    index,
                    "blockchain_committed: no pending state root to persist"
                );
            }
            Err(err) => {
                error!(
                    target: "neo::state_service",
                    index,
                    %err,
                    "blockchain_committed: failed to persist state root"
                );
            }
        }
    }
}

impl crate::events::handlers::CommittingHandler for StateServiceCommitHandlers {
    fn run_during_fast_sync(&self) -> bool {
        StateServiceCommitHandlers::run_during_fast_sync(self)
    }

    fn needs_execution_receipts(&self) -> bool {
        StateServiceCommitHandlers::needs_execution_receipts(self)
    }

    fn requires_ledger_writes_visible_in_snapshot(&self) -> bool {
        false
    }

    fn blockchain_committing_handler(
        &self,
        system: Option<&crate::neo_system::NeoSystem>,
        block: &neo_protocol::payloads::Block,
        snapshot: &PersistenceDataCache,
        application_executed_list: &[neo_execution::ledger::ApplicationExecuted],
    ) {
        let context = system.map(crate::neo_system::NeoSystem::context);
        StateServiceCommitHandlers::blockchain_committing_handler(
            self,
            context.as_deref().map(|c| c as &dyn StateCommitContext),
            block,
            snapshot,
            application_executed_list,
        );
    }

    fn try_blockchain_committing_handler(
        &self,
        system: Option<&crate::neo_system::NeoSystem>,
        block: &neo_protocol::payloads::Block,
        snapshot: &PersistenceDataCache,
        application_executed_list: &[neo_execution::ledger::ApplicationExecuted],
    ) -> crate::events::handlers::CoreResult<()> {
        let context = system.map(crate::neo_system::NeoSystem::context);
        StateServiceCommitHandlers::try_blockchain_committing_handler(
            self,
            context.as_deref().map(|c| c as &dyn StateCommitContext),
            block,
            snapshot,
            application_executed_list,
        )
        .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)
    }

    fn blockchain_rollback_handler(
        &self,
        system: Option<&crate::neo_system::NeoSystem>,
        block: &neo_protocol::payloads::Block,
        snapshot: &PersistenceDataCache,
    ) -> crate::events::handlers::CoreResult<()> {
        let context = system.map(crate::neo_system::NeoSystem::context);
        StateServiceCommitHandlers::blockchain_rollback_handler(
            self,
            context.as_deref().map(|c| c as &dyn StateCommitContext),
            block,
            snapshot,
        )
        .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)
    }
}

impl crate::events::handlers::CommittedHandler for StateServiceCommitHandlers {
    fn needs_runtime_block_cache_on_commit(&self) -> bool {
        false
    }

    fn blockchain_committed_handler(
        &self,
        system: Option<&crate::neo_system::NeoSystem>,
        block: &neo_protocol::payloads::Block,
    ) {
        let context = system.map(crate::neo_system::NeoSystem::context);
        StateServiceCommitHandlers::blockchain_committed_handler(
            self,
            context.as_deref().map(|c| c as &dyn StateCommitContext),
            block,
        );
    }
}
