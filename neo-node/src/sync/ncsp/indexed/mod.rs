//! Signed role snapshots restore operator-attested indexes in addition to
//! independently anchored Neo state. They require a separate explicit opt-in.

mod archive;
mod chain;
mod commitment;
mod export;
mod format;
mod history_requirements;
mod import;
mod package;
mod policy;
mod records;
mod requirements;
pub(crate) use import::CheckedImport;
pub(super) use package::inspect;
pub(crate) use package::load_target;
pub(crate) use requirements::PluginIndexes;
pub(super) use requirements::Requirements;

use super::state_snapshot::bootstrap::has_incomplete_ncsp_import;
use anyhow::{Context, Result, bail, ensure};
use neo_execution::LedgerContract;
use neo_primitives::UInt256;
use neo_protocol::ProtocolSettings;
use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_rpc_server::tokens_tracker::TokensTrackerService;
use neo_storage::persistence::{Store, StoreCache};
use neo_system::snapshot_history::SnapshotHistory;
use neo_system::{NeoSystem, StateReadsService};
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

pub(crate) use export::export;
pub(crate) use format::VERSION;
pub(in crate::sync) use import::{import, import_with_key};
pub(in crate::sync) use policy::check_installed_policy;
pub(crate) use policy::check_local_policy;

#[cfg(test)]
pub(in crate::sync) fn export_attached(system: &NeoSystem, path: &Path, level: i32) -> Result<()> {
    export::export_stores(&Stores::attached(system)?, system.settings(), path, level)
}

/// Run plugin discovery in a child so no concurrent test sees its paths or settings.
#[cfg(test)]
pub(crate) fn isolated_plugin_test(name: &str, setup: impl FnOnce(&Path)) -> bool {
    const CHILD: &str = "NEO_RS_TEST_INDEXED_PLUGINS";
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return true;
    }
    let temp = tempfile::tempdir().unwrap();
    setup(temp.path());
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name])
        .current_dir(temp.path())
        .env(CHILD, name)
        .env("NEO_PLUGINS_DIR", temp.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// The package controls neither store names nor host paths. Each destination
/// comes from the receiving node's configured services.
struct Stores {
    primary: Arc<dyn Store>,
    logs: Option<Arc<ApplicationLogsService>>,
    tracker: Option<Arc<TokensTrackerService>>,
    reads: Option<Arc<StateReadsService>>,
    full: bool,
}

impl Stores {
    fn attached(system: &NeoSystem) -> Result<Self> {
        let reads = system.state_reads();
        Ok(Self {
            primary: system.store(),
            logs: system.get_service::<ApplicationLogsService>()?,
            tracker: system.get_service::<TokensTrackerService>()?,
            reads: reads.is_enabled().then_some(reads),
            full: system
                .state_commit_handlers()
                .is_some_and(|h| h.is_full_state()),
        })
    }

    fn store(&self, section: format::Section) -> Option<Arc<dyn Store>> {
        match section {
            format::Section::Chain => Some(self.primary.clone()),
            format::Section::Logs => self.logs.as_ref().map(|s| s.store()),
            format::Section::Tokens => self.tracker.as_ref().map(|s| s.store()),
            format::Section::Reads => self.reads.as_ref().and_then(|s| s.persistent_store()),
        }
    }

    fn verify_source(&self, tip: &chain::Tip, h: &SnapshotHistory) -> Result<()> {
        if let Some(logs) = &self.logs {
            logs.verify_snapshot_tip(h.height, &tip.hash, &tip.transactions)
                .map_err(anyhow::Error::msg)?;
        }
        if let Some(tracker) = &self.tracker {
            let checkpoint = tracker
                .try_required_checkpoint()
                .map_err(anyhow::Error::msg)?;
            ensure!(
                checkpoint.is_some_and(|c| c.verifies(h.network, h.height, tip.hash)),
                "indexed NCSP TokensTracker checkpoint is missing or stale"
            );
        }
        if let Some(reads) = &self.reads {
            reads
                .reload_snapshot(h.height)
                .map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }

    fn check_destination(&self, h: &SnapshotHistory, genesis: UInt256) -> Result<()> {
        Requirements::from_stores(self).check(h)?;
        if let Some(logs) = &self.logs {
            ensure!(
                logs.settings().enabled
                    && !logs.is_disabled()
                    && logs.settings().network == h.network,
                "ApplicationLogs configuration differs from the signed source"
            );
        }
        if let Some(tracker) = &self.tracker {
            ensure!(
                !tracker.is_disabled() && tracker.settings().network == h.network,
                "TokensTracker is disabled or configured for a different network"
            );
        }
        if let Some(reads) = &self.reads {
            ensure!(
                reads.has_persistent_store(),
                "enable persistent StateReads before importing an indexed NCSP"
            );
        }
        if !has_incomplete_ncsp_import(&self.primary) {
            self.check_genesis_indexes(h.network, genesis)?;
        }
        Ok(())
    }

    // A fresh restore may claim empty indexes or a matching genesis. Checking
    // the log tip also rejects a later NCSP anchor left beside the H0 cursor.
    fn check_genesis_indexes(&self, network: u32, genesis: UInt256) -> Result<()> {
        if let Some(logs) = &self.logs
            && !empty(&logs.store())?
        {
            logs.verify_snapshot_tip(0, &genesis, &[])
                .map_err(anyhow::Error::msg)
                .context("NCSP refuses to overwrite a populated ApplicationLogs store")?;
        }
        if let Some(tracker) = &self.tracker
            && !empty(&tracker.store())?
        {
            let checkpoint = tracker
                .try_persisted_checkpoint()
                .map_err(anyhow::Error::msg)?;
            ensure!(
                checkpoint.is_some_and(|c| c.verifies(network, 0, genesis)),
                "NCSP refuses to overwrite a populated TokensTracker store"
            );
        }
        if let Some(reads) = &self.reads
            && let Some(store) = reads.persistent_store()
            && !empty(&store)?
        {
            reads
                .reload_snapshot(0)
                .map_err(anyhow::Error::msg)
                .context("NCSP refuses to overwrite a populated StateReads store")?;
        }
        Ok(())
    }

    fn reload(&self, tip: &chain::Tip, history: &mut SnapshotHistory) -> Result<()> {
        history.full_state = self.full;
        if let Some(logs) = &self.logs {
            logs.reload_snapshot(history.height, &tip.hash, &tip.transactions)
                .map_err(anyhow::Error::msg)?;
            if let Some(meta) = &mut history.application_logs {
                meta.verified_from = tip.logs_from;
            }
        } else {
            history.application_logs = None;
        }
        if let Some(tracker) = &self.tracker {
            tracker
                .reload_snapshot(history.network, history.height, tip.hash)
                .map_err(anyhow::Error::msg)?;
            let seed = history.tokens_tracker.take().and_then(|s| s.seed);
            history.tokens_tracker = Some(super::history::token_history(tracker.settings(), seed));
        } else {
            history.tokens_tracker = None;
        }
        if let Some(reads) = &self.reads {
            reads
                .reload_snapshot(history.height)
                .map_err(anyhow::Error::msg)?;
        } else {
            history.state_reads = None;
        }
        Ok(())
    }
}

pub(super) fn check_fresh_indexes(system: &NeoSystem) -> Result<()> {
    Stores::attached(system)?
        .check_genesis_indexes(system.settings().network, system.genesis_block().hash())
}

fn empty(store: &Arc<dyn Store>) -> Result<bool> {
    Ok(store
        .try_snapshot()?
        .seek_limited_bytes(
            None,
            None,
            neo_storage::persistence::SeekDirection::Forward,
            1,
        )
        .is_empty())
}

pub(in crate::sync) fn check_header(path: &Path) -> Result<()> {
    format::Manifest::read_header(&mut File::open(path)?).map(|_| ())
}
