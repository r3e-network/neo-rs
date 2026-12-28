//! Exchange indexes for a fresh offline replay, attached before genesis.

use anyhow::{Context, Result, ensure};
use neo_execution::LedgerContract;
use neo_primitives::UInt256;
use neo_rpc_server::application_logs::{ApplicationLogsService, ApplicationLogsSettings};
use neo_rpc_server::tokens_tracker::{TokensTracker, TokensTrackerService, TokensTrackerSettings};
use neo_storage::persistence::{Store, StoreCache};
use neo_system::state_service::{FlatHistoryStore, StaticFileConfig};
use neo_system::{NeoSystem, StateReadsConfig};
use std::{fs, path::Path, sync::Arc};

pub(super) struct Indexes {
    system: Arc<NeoSystem>,
    logs: Arc<ApplicationLogsService>,
    tokens: Arc<TokensTrackerService>,
    history: Arc<FlatHistoryStore>,
}

pub(super) fn attach(system: &Arc<NeoSystem>, root: &Path) -> Result<Indexes> {
    let reads = system.state_reads();
    let cache = StoreCache::new_from_snapshot(system.store().try_snapshot()?);
    ensure!(
        LedgerContract::new()
            .get_block_hash_by_index(&cache, 0)?
            .is_none()
            && system.get_service::<ApplicationLogsService>()?.is_none()
            && system.get_service::<TokensTrackerService>()?.is_none()
            && !reads.has_persistent_store(),
        "attach replay indexes once, before genesis"
    );

    // Match neo-node's default plugin paths. Never follow NEO_PLUGINS_DIR
    // into a running node or merge an earlier run into this replay.
    let network = system.settings().network;
    let data = root.join("data");
    fs::create_dir_all(&data)?;
    let plugins = data.join("Plugins");
    fs::create_dir(&plugins).context("replay requires a fresh data/Plugins directory")?;
    // As on a fresh pruned node, persist the root-to-height records alongside
    // the reverse changesets. The former are part of the NCSP chain section.
    let handlers = system
        .state_commit_handlers()
        .context("missing StateService")?;
    ensure!(
        !handlers.is_full_state() && handlers.flat_history().is_none(),
        "indexed replay requires a fresh pruned StateService"
    );
    let history = Arc::new(FlatHistoryStore::open(
        &data.join("mainnet/history"),
        StaticFileConfig::default(),
        false,
    )?);
    ensure!(
        history.next_height() == 0,
        "unexpected existing replay history"
    );
    let open = |plugin: &str, prefix: &str| -> Result<Arc<dyn Store>> {
        let dir = plugins.join(plugin);
        fs::create_dir(&dir)?;
        let path = dir.join(format!("{prefix}_{network:08X}"));
        system
            .store_provider()
            .get_store(path.to_str().context("non-UTF8 plugin path")?)
            .with_context(|| format!("open {plugin} for offline replay"))
    };
    let logs = Arc::new(ApplicationLogsService::try_new(
        ApplicationLogsSettings {
            enabled: true,
            network,
            ..Default::default()
        },
        open("ApplicationLogs", "ApplicationLogs")?,
    )?);
    let settings = TokensTrackerSettings {
        network,
        enabled_trackers: vec!["NEP-11".into(), "NEP-17".into()],
        track_history: true,
        ..Default::default()
    };
    let store = open("TokensTracker", &settings.db_path)?;
    let tracker = Arc::new(
        TokensTracker::open(settings.clone(), store.clone(), system.clone())
            .map_err(anyhow::Error::msg)?,
    );
    let tokens = Arc::new(TokensTrackerService::with_runtime(
        settings,
        store,
        tracker.clone(),
    ));
    let reads_store = open("StateReads", "StateReads")?;

    handlers.set_flat_history(Some(history.clone()));
    system.add_service::<ApplicationLogsService, _>(logs.clone())?;
    system.register_committing_handler(logs.clone())?;
    system.register_committed_handler(logs.clone())?;
    system.register_committing_handler(tracker.clone())?;
    system.register_committed_handler(tracker)?;
    system.add_service::<TokensTrackerService, _>(tokens.clone())?;
    reads.set_config(StateReadsConfig::default());
    reads.set_persistent_store(reads_store);
    reads.set_enabled(true);
    Ok(Indexes {
        system: system.clone(),
        logs,
        tokens,
        history,
    })
}

impl Indexes {
    /// Keep all execution callbacks and receipt comparisons per block.
    /// Only the disk flushes share a boundary with the staged audit rows.
    pub(super) fn durable_batch(
        &self,
        height: u32,
        process: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let handlers = self
            .system
            .state_commit_handlers()
            .context("missing StateService")?;
        handlers.begin_flat_history_batch();
        let result = process();
        handlers.finish_flat_history_batch(result.is_ok(), false);
        result?;
        self.flush(height)
    }

    fn flush(&self, height: u32) -> Result<()> {
        self.history.sync_durable()?;
        ensure!(
            height.checked_add(1) == Some(self.history.next_height()),
            "flat history is incomplete at {height}"
        );
        ensure!(
            !self.logs.is_disabled() && self.logs.error_count() == 0,
            "ApplicationLogs failed during replay"
        );
        self.logs.try_flush_durable()?;
        ensure!(
            !self.tokens.is_disabled() && self.tokens.error_count() == 0,
            "TokensTracker failed during replay"
        );
        self.tokens.store().try_flush_durable()?;
        self.system
            .state_reads()
            .try_flush_durable()
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }

    /// Check the quiescent tip. The NCSP exporter separately audits history.
    pub(super) fn finish(&self, height: u32, hash: UInt256) -> Result<()> {
        self.flush(height)?;
        let ledger = LedgerContract::new();
        let cache = StoreCache::new_from_snapshot(self.system.store().try_snapshot()?);
        ensure!(
            ledger.current_index(&cache)? == height
                && ledger.current_hash(&cache)? == hash
                && ledger.get_block_hash_by_index(&cache, height)? == Some(hash),
            "replay ledger tip does not match block {height}"
        );
        let tip = ledger
            .get_trimmed_block(&cache, &hash)?
            .context("missing replay tip block")?;
        ensure!(
            tip.header.index() == height && tip.header.hash() == hash,
            "inconsistent replay tip header at {height}"
        );
        self.logs
            .verify_snapshot_tip(height, &hash, &tip.hashes)
            .map_err(anyhow::Error::msg)?;

        let checkpoint = self
            .tokens
            .try_required_checkpoint()
            .map_err(anyhow::Error::msg)?;
        ensure!(
            checkpoint.is_some_and(|c| c.verifies(self.system.settings().network, height, hash)),
            "TokensTracker checkpoint does not match the replay network and block {height}"
        );

        // StateReads can serve cached reads after a disk failure. Require the
        // persisted ranges to cover every block, including empty blocks.
        let reads = self.system.state_reads();
        reads.reload_snapshot(height).map_err(anyhow::Error::msg)?;
        ensure!(
            reads.contiguous_completed_height() == Some(height),
            "StateReads coverage is incomplete from genesis through {height}"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_execution::ledger::create_genesis_block;
    use neo_protocol::payloads::Block;
    use neo_validator::executor::NeoExecutor;

    fn fresh(root: &Path) -> Result<Arc<NeoSystem>> {
        let executor = NeoExecutor::open_with_batch_durability_checkpoint_replay(
            neo_protocol::ProtocolSettings::mainnet(),
            &root.join("data/mainnet"),
            true,
        )?;
        Ok(executor.replay_system().clone())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replay_indexes_follow_genesis_and_reject_a_read_gap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let system = fresh(dir.path())?;
        let indexes = attach(&system, dir.path())?;
        let genesis = create_genesis_block(system.settings());
        system.persist_block_without_runtime_cache(genesis.clone())?;
        indexes.finish(0, genesis.hash())?;
        let settings = indexes.tokens.settings();
        assert!(settings.enabled_nep11() && settings.enabled_nep17() && settings.track_history);
        assert_eq!(settings.max_transfers_per_account, None);
        assert_eq!(settings.retention_blocks, None);
        assert_eq!(indexes.logs.retention_blocks(), None);
        for prefix in [
            "ApplicationLogs/ApplicationLogs",
            "TokensTracker/TokensBalanceData",
            "StateReads/StateReads",
        ] {
            let path = format!("data/Plugins/{prefix}_{:08X}", system.settings().network);
            assert!(dir.path().join(path).is_dir());
        }
        let mut block = Block::new();
        block.header.set_index(1);
        block.header.set_prev_hash(genesis.hash());
        block.header.set_timestamp(genesis.timestamp() + 1_000);
        block
            .header
            .set_next_consensus(*genesis.header.next_consensus());
        let hash = block.hash();
        system.persist_block_without_runtime_cache(block)?;
        indexes.finish(1, hash)?;
        assert!(indexes.finish(0, genesis.hash()).is_err());
        assert!(indexes.finish(1, genesis.hash()).is_err());

        let reads = system.state_reads();
        reads.reset_all().map_err(anyhow::Error::msg)?;
        reads.commit_empty_blocks([1]);
        let error = indexes.finish(1, hash).unwrap_err();
        assert!(error.to_string().contains("StateReads coverage"));
        system.shutdown().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replay_indexes_reject_existing_plugins_and_another_network_cursor() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let system = fresh(dir.path())?;
        let previous = tempfile::tempdir()?;
        fs::create_dir_all(previous.path().join("data/Plugins"))?;
        assert!(attach(&system, previous.path()).is_err());
        let indexes = attach(&system, dir.path())?;
        let genesis = create_genesis_block(system.settings());
        let hash = genesis.hash();
        system.persist_block_without_runtime_cache(genesis)?;
        indexes.finish(0, hash)?;

        // A checkpoint for the same height and hash on another network
        // must fail even though the in-memory runtime reached genesis.
        indexes
            .tokens
            .reset_store_after_rollback()
            .map_err(anyhow::Error::msg)?;
        let mut other = indexes.tokens.settings().clone();
        other.network ^= 1;
        TokensTrackerService::new(other, indexes.tokens.store())
            .commit_external_range(Default::default(), Some(0), 0, Some(hash))
            .map_err(anyhow::Error::msg)?;
        let error = indexes.finish(0, hash).unwrap_err();
        assert!(error.to_string().contains("TokensTracker checkpoint"));
        system.shutdown().await?;
        Ok(())
    }
}
