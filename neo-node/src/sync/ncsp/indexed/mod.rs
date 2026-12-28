//! Signed role snapshots restore operator-attested indexes in addition to
//! independently anchored Neo state. They require a separate explicit opt-in.

mod archive;
mod chain;
mod commitment;
mod export;
mod format;
mod import;
mod package;
mod records;
pub(super) use package::inspect;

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
pub(in crate::sync) use format::VERSION;
pub(in crate::sync) use import::{import, import_with_key};

#[cfg(test)]
pub(super) fn export_attached(system: &NeoSystem, path: &Path, level: i32) -> Result<()> {
    export::export_stores(&Stores::attached(system)?, system.settings(), path, level)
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
        if self.full {
            ensure!(
                h.full_state && h.compact_through.is_none(),
                "a full-state node requires a complete archive snapshot"
            );
        }
        let interrupted = has_incomplete_ncsp_import(&self.primary);
        if let Some(logs) = &self.logs {
            let src = h
                .application_logs
                .as_ref()
                .context("indexed NCSP lacks required ApplicationLogs")?;
            ensure!(
                logs.settings().enabled
                    && !logs.is_disabled()
                    && logs.settings().network == h.network
                    && logs.retention_blocks() == src.retention_blocks,
                "ApplicationLogs configuration differs from the signed source"
            );
            if !interrupted && !empty(&logs.store())? {
                let observed = logs.inspect_tip(0, &genesis, &[])?;
                ensure!(
                    observed.watermark == Some((0, genesis)) && observed.block_available,
                    "NCSP refuses to overwrite a populated ApplicationLogs store"
                );
            }
        }
        if let Some(tracker) = &self.tracker {
            let src = h
                .tokens_tracker
                .as_ref()
                .context("indexed NCSP lacks required TokensTracker")?;
            let local = tracker.settings();
            ensure!(
                !tracker.is_disabled()
                    && local.network == h.network
                    && (!local.enabled_nep11() || src.nep11)
                    && (!local.enabled_nep17() || src.nep17)
                    && (!local.track_history || src.transfers)
                    && local.retention_blocks == src.retention_blocks
                    && local.max_transfers_per_account == src.max_transfers_per_account,
                "signed TokensTracker history does not match the configured trackers or retention"
            );
            if !interrupted && !empty(&tracker.store())? {
                let checkpoint = tracker
                    .try_persisted_checkpoint()
                    .map_err(anyhow::Error::msg)?;
                ensure!(
                    checkpoint.is_some_and(|c| c.verifies(h.network, 0, genesis)),
                    "NCSP refuses to overwrite a populated TokensTracker store"
                );
            }
        }
        if let Some(reads) = &self.reads {
            let src = h
                .state_reads
                .as_ref()
                .context("indexed NCSP lacks required StateReads")?;
            let store = reads
                .persistent_store()
                .context("enable persistent StateReads before importing an indexed NCSP")?;
            ensure!(
                reads.retention_blocks() == src.retention_blocks,
                "StateReads retention differs from the signed source"
            );
            if !interrupted && !empty(&store)? {
                reads
                    .reload_snapshot(0)
                    .map_err(anyhow::Error::msg)
                    .context("NCSP refuses to overwrite a populated StateReads store")?;
            }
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
