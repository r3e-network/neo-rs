//! Match a recipient's index policy to a signed manifest, without opening
//! a database. A match does not establish ledger or receipt continuity.

use super::Stores;
use crate::config::{NodeConfig, NodeRole};
use anyhow::{Context, Result, ensure};
use neo_protocol::ProtocolSettings;
use neo_rpc_server::application_logs::ApplicationLogsSettings;
use neo_rpc_server::tokens_tracker::TokensTrackerSettings;
use neo_system::snapshot_history::SnapshotHistory;
use serde::Serialize;

#[cfg(test)]
mod tests;

/// Keep the report independent of paths, credentials and service settings.
/// A missing index imposes no requirements on that section of the package.
#[derive(Debug, Serialize)]
pub(in crate::sync::ncsp) struct Requirements {
    full_state: bool,
    application_logs: Option<Logs>,
    tokens_tracker: Option<Tokens>,
    state_reads: Option<Reads>,
}

#[derive(Debug, Serialize)]
struct Logs {
    retention_blocks: Option<u32>,
}

#[derive(Debug, Serialize)]
struct Tokens {
    nep17: bool,
    nep11: bool,
    transfers: bool,
    retention_blocks: Option<u32>,
    max_transfers_per_account: Option<u32>,
}

impl From<&TokensTrackerSettings> for Tokens {
    fn from(settings: &TokensTrackerSettings) -> Self {
        Self {
            nep17: settings.enabled_nep17(),
            nep11: settings.enabled_nep11(),
            transfers: settings.track_history,
            retention_blocks: settings.retention_blocks,
            max_transfers_per_account: settings.max_transfers_per_account,
        }
    }
}

#[derive(Debug, Serialize)]
struct Reads {
    persistent: bool,
    retention_blocks: Option<u32>,
}

/// Match startup's optional plugin discovery before inspecting, exporting or
/// restoring indexes. An explicit TOML section overrides its legacy file.
pub(crate) struct PluginIndexes {
    pub(crate) logs: Option<ApplicationLogsSettings>,
    pub(crate) tracker: Option<TokensTrackerSettings>,
}

impl PluginIndexes {
    pub(crate) fn resolve(config: &NodeConfig, settings: &ProtocolSettings) -> Result<Self> {
        for (plugin, network) in [
            (
                "StateService",
                config.state_service.as_ref().and_then(|s| s.network),
            ),
            (
                "ApplicationLogs",
                config.application_logs.as_ref().and_then(|s| s.network),
            ),
            (
                "TokensTracker",
                config.tokens_tracker.as_ref().and_then(|s| s.network),
            ),
        ] {
            ensure!(
                network.is_none_or(|n| n == settings.network),
                "{plugin} network does not match the target network"
            );
        }
        Ok(Self {
            logs: config
                .application_logs_settings(settings)?
                .filter(|s| s.network == settings.network),
            tracker: config
                .tokens_tracker_settings(settings)?
                .filter(|s| s.network == settings.network),
        })
    }
}

impl Requirements {
    pub(in crate::sync::ncsp) fn from_config(
        config: &NodeConfig,
        settings: &ProtocolSettings,
    ) -> Result<Self> {
        ensure!(
            config.role != Some(NodeRole::NeoFs),
            "NeoFS storage nodes cannot import an N3 snapshot"
        );
        config.validate_role_indexes(settings)?;
        let indexes = PluginIndexes::resolve(config, settings)?;
        let state_reads = if let Some(reads) = config.state_reads.as_ref().filter(|s| s.enabled) {
            ensure!(
                reads.network.is_none_or(|n| n == settings.network),
                "StateReads network does not match the target network"
            );
            ensure!(
                reads.persist.unwrap_or(true),
                "indexed NCSP requires persistent StateReads"
            );
            Some(Reads {
                persistent: true,
                retention_blocks: reads.retention_blocks.filter(|&n| n > 0),
            })
        } else {
            None
        };
        if let Some(needed) = config.fast_sync.require_history {
            needed.check_services(indexes.logs.is_some(), state_reads.is_some())?;
        }
        Ok(Self {
            full_state: config
                .state_service_settings(settings)?
                .is_some_and(|s| s.full_state),
            application_logs: indexes.logs.map(|s| Logs {
                retention_blocks: s.retention_blocks,
            }),
            tokens_tracker: indexes.tracker.as_ref().map(Tokens::from),
            state_reads,
        })
    }

    /// Restore always uses the services actually attached to the system.
    pub(super) fn from_stores(stores: &Stores) -> Self {
        Self {
            full_state: stores.full,
            application_logs: stores.logs.as_ref().map(|logs| Logs {
                retention_blocks: logs.retention_blocks(),
            }),
            tokens_tracker: stores
                .tracker
                .as_ref()
                .map(|tracker| Tokens::from(tracker.settings())),
            state_reads: stores.reads.as_ref().map(|reads| Reads {
                persistent: reads.has_persistent_store(),
                retention_blocks: reads.retention_blocks(),
            }),
        }
    }

    pub(in crate::sync::ncsp) fn check(&self, h: &SnapshotHistory) -> Result<()> {
        if self.full_state {
            ensure!(
                h.full_state && h.compact_through.is_none(),
                "a full-state node requires a complete archive snapshot"
            );
        }
        if let Some(local) = &self.application_logs {
            let src = h
                .application_logs
                .as_ref()
                .context("indexed NCSP lacks required ApplicationLogs")?;
            ensure!(
                local.retention_blocks == src.retention_blocks,
                "ApplicationLogs configuration differs from the signed source (retention_blocks)"
            );
            // chain::check verifies actual receipts from cutoff + 1. An
            // anchor at the tip leaves no executed block to check.
            ensure!(
                h.compact_through.unwrap_or(0) < h.height,
                "cannot label an unexecuted tip as an indexed log"
            );
        }
        if let Some(local) = &self.tokens_tracker {
            let src = h
                .tokens_tracker
                .as_ref()
                .context("indexed NCSP lacks required TokensTracker")?;
            ensure!(
                !local.nep17 || src.nep17,
                "indexed NCSP lacks required NEP-17 tracking"
            );
            ensure!(
                !local.nep11 || src.nep11,
                "indexed NCSP lacks required NEP-11 tracking"
            );
            ensure!(
                !local.transfers || src.transfers,
                "indexed NCSP lacks required transfer history"
            );
            ensure!(
                local.retention_blocks == src.retention_blocks,
                "TokensTracker retention_blocks differs from the signed source"
            );
            ensure!(
                local.max_transfers_per_account == src.max_transfers_per_account,
                "TokensTracker max_transfers_per_account differs from the signed source"
            );
        }
        if let Some(local) = &self.state_reads {
            let src = h
                .state_reads
                .as_ref()
                .context("indexed NCSP lacks required StateReads")?;
            ensure!(
                local.persistent && src.persistent,
                "indexed NCSP requires persistent StateReads"
            );
            ensure!(
                local.retention_blocks == src.retention_blocks,
                "StateReads retention differs from the signed source"
            );
        }
        Ok(())
    }
}
