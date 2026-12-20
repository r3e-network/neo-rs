use crate::neo_system::NeoSystem;
use neo_execution::ledger::ApplicationExecuted;
use neo_protocol::payloads::Block;
use neo_storage::persistence::PersistenceDataCache;
use neo_wallets::Wallet;
use std::sync::Arc;

/// Result alias using a boxed thread-safe error for event handler callbacks.
pub type CoreResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Handler of Committed event from Blockchain.
/// Triggered after a new block is committed and state has been updated.
pub trait CommittedHandler {
    /// Indicates whether this handler reads the runtime committed-block cache
    /// during [`CommittedHandler::blockchain_committed_handler`].
    fn needs_runtime_block_cache_on_commit(&self) -> bool {
        true
    }

    /// Called after a block has been committed and its state updated.
    fn blockchain_committed_handler(&self, system: Option<&NeoSystem>, block: &Block);
}

/// Handler of Committing event from Blockchain.
/// Triggered when a new block is committing, state is still in the cache.
pub trait CommittingHandler {
    /// Indicates whether this handler should run during fast sync
    fn run_during_fast_sync(&self) -> bool {
        false
    }

    /// Indicates whether this handler reads `application_executed_list`.
    fn needs_execution_receipts(&self) -> bool {
        true
    }

    /// Indicates whether this handler requires pending LedgerContract writes
    /// to be visible through `snapshot` reads during the committing phase.
    ///
    /// Handlers that never read LedgerContract keys from the snapshot may
    /// return `false`, allowing the empty-block fast path to stage those
    /// immutable index entries directly for commit.
    fn requires_ledger_writes_visible_in_snapshot(&self) -> bool {
        true
    }

    /// Called when a block is committing, while its state is still in the cache.
    fn blockchain_committing_handler(
        &self,
        system: Option<&NeoSystem>,
        block: &Block,
        snapshot: &PersistenceDataCache,
        application_executed_list: &[ApplicationExecuted],
    );

    /// Fallible committing hook used by protocol-critical handlers.
    fn try_blockchain_committing_handler(
        &self,
        system: Option<&NeoSystem>,
        block: &Block,
        snapshot: &PersistenceDataCache,
        application_executed_list: &[ApplicationExecuted],
    ) -> CoreResult<()> {
        self.blockchain_committing_handler(system, block, snapshot, application_executed_list);
        Ok(())
    }

    /// Discards state staged by the committing hook after a failed participant
    /// vote, store commit, or runtime-cache update. Stateless handlers need no
    /// rollback and retain the default no-op.
    fn blockchain_rollback_handler(
        &self,
        _system: Option<&NeoSystem>,
        _block: &Block,
        _snapshot: &PersistenceDataCache,
    ) -> CoreResult<()> {
        Ok(())
    }
}

/// Handler of WalletChanged event from the WalletProvider.
/// Triggered when a new wallet is assigned to the node.
pub trait WalletChangedHandler {
    /// Called when the node's active wallet changes.
    fn wallet_provider_wallet_changed_handler(&self, wallet: Option<Arc<dyn Wallet>>);
}
