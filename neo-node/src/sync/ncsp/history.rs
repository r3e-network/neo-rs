//! Persist provenance and check plugin durability before publishing an import.

use super::format::NcspV3Manifest;
use super::v3::hints::VerifiedTokenHintsReport;
use anyhow::{Context, Result, ensure};
use neo_execution::LedgerContract;
use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_rpc_server::tokens_tracker::{TokensTrackerService, TokensTrackerSettings};
use neo_system::NeoSystem;
use neo_system::snapshot_history::{
    LogHistory, ReadHistory, SnapshotHistory, TokenHistory, TokenSeed,
};

/// The same contract and hardfork gates as ordinary startup apply to the
/// imported tip, including when the previous partial ledger was unreadable.
pub(super) fn publish(system: &std::sync::Arc<NeoSystem>, history: &SnapshotHistory) -> Result<()> {
    ensure!(
        system.current_block_index() == history.height
            && system.settings().network == history.network,
        "NCSP runtime tip differs from the verified checkpoint"
    );
    crate::startup::validate_chain_state(system)?;
    super::state_snapshot::bootstrap::finish_import(&system.store(), Some(history))
}

pub(super) fn token_history(
    config: &TokensTrackerSettings,
    seed: Option<TokenSeed>,
) -> TokenHistory {
    TokenHistory {
        nep17: config.enabled_nep17(),
        nep11: config.enabled_nep11(),
        transfers: config.track_history,
        retention_blocks: config.retention_blocks,
        max_transfers_per_account: config.max_transfers_per_account,
        seed,
    }
}

/// If the node has a durable plugin store, a successful in-memory commit is
/// insufficient. Keep the import marker until the last enabled index is safe.
pub(super) fn flush_indexes(system: &NeoSystem) -> Result<()> {
    if let Some(logs) = system.get_service::<ApplicationLogsService>()? {
        ensure!(
            !logs.is_disabled(),
            "ApplicationLogs disabled during NCSP import"
        );
        if logs.store().supports_durable_writes() {
            logs.try_flush_durable()
                .map_err(|e| anyhow::anyhow!("flush NCSP ApplicationLogs: {e}"))?;
        }
    }
    if let Some(tracker) = system.get_service::<TokensTrackerService>()? {
        ensure!(
            !tracker.is_disabled(),
            "TokensTracker disabled during NCSP import"
        );
        let store = tracker.store();
        if store.supports_durable_writes() {
            store
                .try_flush_durable()
                .context("flush NCSP TokensTracker")?;
        }
    }
    let reads = system.state_reads();
    if reads
        .persistent_store()
        .is_some_and(|s| s.supports_durable_writes())
    {
        reads.try_flush_durable().map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

pub(super) fn compact_history(
    system: &NeoSystem,
    manifest: &NcspV3Manifest,
    version: u8,
    verified: &VerifiedTokenHintsReport,
) -> Result<SnapshotHistory> {
    let tip = manifest.tip_height;
    let hash = manifest.tip_header.hash();
    let cutoff = manifest.cutoff_height;
    let mut application_logs = None;
    let mut tokens_tracker = None;
    if let Some(logs) = system.get_service::<ApplicationLogsService>()?
        && logs.settings().enabled
    {
        let retention = logs.retention_blocks();
        let verified_from = if tip > cutoff {
            let cache = system.try_read_snapshot()?;
            let ledger_tip = LedgerContract::new()
                .get_trimmed_block(&cache, &hash)?
                .context("missing NCSP tip when checking ApplicationLogs")?;
            logs.verify_snapshot_tip(tip, &hash, &ledger_tip.hashes)
                .map_err(anyhow::Error::msg)?;
            let floor = retention.map_or(0, |blocks| tip.saturating_sub(blocks.saturating_sub(1)));
            Some((cutoff + 1).max(floor))
        } else {
            ensure!(
                logs.inspect_tip(tip, &hash, &[])?.unexecuted_anchor,
                "ApplicationLogs is missing its NCSP cutoff marker"
            );
            None
        };
        application_logs = Some(LogHistory {
            retention_blocks: retention,
            verified_from,
            block_logs: None,
            transaction_logs: None,
        });
    }
    if let Some(tracker) = system.get_service::<TokensTrackerService>()? {
        let checkpoint = tracker
            .try_required_checkpoint()
            .map_err(anyhow::Error::msg)?;
        ensure!(
            checkpoint.is_some_and(|c| c.verifies(manifest.network_magic, tip, hash)),
            "TokensTracker did not reach the NCSP tip"
        );
        let seed = TokenSeed {
            height: cutoff,
            holder_hints: manifest.total_token_holder_hints,
            nep17_verified: verified.nep17_verified as u64,
            nep11_verified: verified.nep11_verified as u64,
        };
        tokens_tracker = Some(token_history(tracker.settings(), Some(seed)));
    }
    let reads = system.state_reads();
    if application_logs.is_some() || tokens_tracker.is_some() {
        tracing::warn!(
            target: "neo::ncsp",
            cutoff, tip, holder_hints = manifest.total_token_holder_hints,
            "compact NCSP omits execution logs and transfers through the cutoff. Non-native holder coverage depends on verified hints. Use an indexed snapshot for earlier receipts"
        );
    }
    Ok(SnapshotHistory {
        version,
        source: None,
        network: manifest.network_magic,
        height: tip,
        block_hash: hash.to_string(),
        state_root: manifest.tip_state_root.root_hash.to_string(),
        ledger_from: manifest.anchor_window_start,
        compact_through: Some(cutoff),
        full_state: system
            .state_commit_handlers()
            .is_some_and(|h| h.is_full_state()),
        application_logs,
        tokens_tracker,
        state_reads: reads.is_enabled().then(|| ReadHistory {
            retention_blocks: reads.retention_blocks(),
            persistent: reads.has_persistent_store(),
            coverage: None,
        }),
    })
}
