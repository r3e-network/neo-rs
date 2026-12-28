//! Startup watermark checks for the ledger, state roots, logs and token index.
//!
//! `StaticFileStore` already truncates uncommitted trailing bytes against the
//! atomic `MDBX` `StaticFileHead` on open. This module inspects the logical
//! block-height cursors across the node's stores at startup, surfaces lagging
//! asynchronous pipelines, and flags critical ahead-of-ledger skew caused by
//! power loss or torn writes without silently deleting persisted chain data.

use crate::config::NodeRole;
use anyhow::{Context, Result, ensure};
use neo_execution::LedgerContract;
use neo_primitives::UInt256;
use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_rpc_server::tokens_tracker::TokensTrackerService;
use neo_storage::persistence::{SeekDirection, Store};
use neo_system::NeoSystem;
use std::sync::Arc;
use tracing::{error, info, warn};

mod tokens;

/// Before the first genesis commit, even optional plugins must be empty.
/// On an initialized ledger only required indexes need startup reconciliation.
/// A committed genesis can be reconstructed without historical state, so a
/// retry can fill just the required store still empty after a crash.
pub(crate) fn prepare_required_indexes(
    system: &Arc<NeoSystem>,
    role: Option<NodeRole>,
) -> Result<()> {
    let genesis = system.genesis_block().hash();
    if !matches!(role, Some(NodeRole::Exchange | NodeRole::Archive)) {
        let snapshot = system.try_read_snapshot()?;
        if !LedgerContract::new().contains_block(&snapshot, &genesis) {
            check_empty_indexes(system, false)?;
        }
        return Ok(());
    }
    check_required_indexes(system, role)?;
    {
        let snapshot = system.try_read_snapshot()?;
        let ledger = LedgerContract::new();
        if !ledger.contains_block(&snapshot, &genesis) || ledger.current_index(&snapshot)? != 0 {
            return Ok(());
        }
        ensure!(
            ledger.current_hash(&snapshot)? == genesis
                && ledger.get_block_hash_by_index(&snapshot, 0)? == Some(genesis),
            "Cannot rebuild genesis indexes with inconsistent ledger headers"
        );
    }
    let logs = system
        .get_service::<ApplicationLogsService>()?
        .context("ApplicationLogs is required for genesis recovery")?;
    let tracker = system
        .get_service::<TokensTrackerService>()?
        .context("TokensTracker is required for genesis recovery")?;
    let need_logs = logs.inspect_tip(0, &genesis, &[])?.watermark.is_none();
    let need_tracker = tracker
        .try_required_checkpoint()
        .map_err(anyhow::Error::msg)?
        .is_none();
    if !need_logs {
        check_required_logs_index(0, genesis, &[], Some(&logs))?;
    } else {
        require_empty("ApplicationLogs", logs.store().as_ref())?;
    }
    if need_tracker {
        require_empty("TokensTracker", tracker.store().as_ref())?;
    }
    if need_logs || need_tracker {
        info!(target: "neo", need_logs, need_tracker, "restoring missing genesis indexes on an isolated snapshot");
        crate::sync::import_acc::parallel_replay::replay_genesis_indexes(
            system,
            need_logs.then_some(logs.as_ref()),
            need_tracker.then_some(tracker.as_ref()),
        )
        .context("failed to restore genesis indexes")?;
    }
    Ok(())
}

/// Gate roles that require both indexes before another block can overwrite
/// evidence of an interrupted commit. No historical completeness is inferred.
pub(crate) fn check_required_indexes(system: &NeoSystem, role: Option<NodeRole>) -> Result<()> {
    if !matches!(role, Some(NodeRole::Exchange | NodeRole::Archive)) {
        return Ok(());
    }
    let logs = system.get_service::<ApplicationLogsService>()?;
    let tracker = system.get_service::<TokensTrackerService>()?;
    let (tip, hash, transactions) = {
        let snapshot = system.try_read_snapshot()?;
        let ledger = LedgerContract::new();
        // Match NeoSystem::persist_genesis_if_absent. Both an empty ledger and
        // an initialized genesis-only chain can report runtime height zero.
        let genesis = system.genesis_block().hash();
        if !ledger.contains_block(&snapshot, &genesis) {
            return check_empty_indexes(system, true);
        }
        let tip = ledger.current_index(&snapshot)?;
        if tip == 0 {
            // Existing genesis-only nodes may not have indexed genesis.
            if let Some(logs) = &logs {
                let cursor = logs.inspect_tip(0, &genesis, &[])?.watermark;
                ensure!(
                    cursor.is_none_or(|cursor| cursor == (0, genesis)),
                    "ApplicationLogs does not match the genesis-only ledger. Check storage paths and restore matching stores"
                );
            }
            return tokens::check_required_tokens_index(
                system.settings().network,
                tip,
                genesis,
                tracker.as_deref(),
            );
        }
        let hash = ledger.current_hash(&snapshot)?;
        let block = ledger
            .get_trimmed_block(&snapshot, &hash)?
            .context("cannot check required indexes without a ledger tip header")?;
        ensure!(
            block.header.index() == tip && block.header.hash() == hash,
            "cannot check required indexes against an inconsistent ledger tip"
        );
        // The source may include StateReads even if this recipient skipped it.
        // Only a locally restored persistent section establishes a lower bound.
        let reads = system.state_reads();
        if reads.is_enabled()
            && reads.has_persistent_store()
            && let Some(history) = neo_system::snapshot_history::SnapshotHistory::read_bound(
                &snapshot,
                system.settings().network,
                tip,
            )
            .map_err(anyhow::Error::msg)?
            && history.version == 4
            && history
                .state_reads
                .is_some_and(|section| section.persistent)
        {
            reads.verify_restored_progress(history.height, tip).map_err(|err| {
                anyhow::anyhow!(
                    "StateReads does not match restored height {} and ledger tip {tip}. {err}. Check the StateReads path and restore matching stores",
                    history.height
                )
            })?;
        }
        (tip, hash, block.hashes)
    };
    check_required_logs_index(tip, hash, &transactions, logs.as_deref()).map_err(|err| {
        anyhow::anyhow!(
            "ApplicationLogs cannot serve ledger tip {tip} ({hash}). {err:#}. Check the configured DB path. Restore matching stores from a backup or replay into fresh storage with indexing enabled. Resuming the same .acc skips existing blocks."
        )
    })?;
    tokens::check_required_tokens_index(system.settings().network, tip, hash, tracker.as_deref())
}

/// Even pre-cursor stores can contain transfers and receipts. Inspect at most
/// one key per attached store before the first genesis commit.
fn check_empty_indexes(system: &NeoSystem, required: bool) -> Result<()> {
    if let Some(logs) = system.get_service::<ApplicationLogsService>()? {
        require_empty("ApplicationLogs", logs.store().as_ref())?;
    } else {
        ensure!(
            !required,
            "ApplicationLogs is required before initializing the ledger"
        );
    }
    if let Some(tracker) = system.get_service::<TokensTrackerService>()? {
        require_empty("TokensTracker", tracker.store().as_ref())?;
    } else {
        ensure!(
            !required,
            "TokensTracker is required before initializing the ledger"
        );
    }
    if let Some(store) = system.state_reads().persistent_store() {
        require_empty("StateReads", store.as_ref())?;
    }
    Ok(())
}

fn require_empty(name: &str, store: &dyn Store) -> Result<()> {
    let snapshot = store
        .try_snapshot()
        .with_context(|| format!("cannot read {name} before indexing genesis"))?;
    ensure!(
        snapshot
            .seek_limited_bytes(None, None, SeekDirection::Forward, 1)
            .is_empty(),
        "Refusing to initialize genesis with a nonempty {name} store. Check the ledger and plugin paths. Restore matching stores or choose fresh storage for the ledger and its indexes"
    );
    Ok(())
}

fn check_required_logs_index(
    tip: u32,
    hash: UInt256,
    transactions: &[UInt256],
    logs: Option<&ApplicationLogsService>,
) -> Result<()> {
    let logs = logs.context("ApplicationLogs service is unavailable")?;
    ensure!(
        logs.settings().enabled && !logs.is_disabled() && logs.error_count() == 0,
        "log indexing is disabled or reported errors"
    );
    let status = logs.inspect_tip(tip, &hash, transactions)?;
    if status.unexecuted_anchor
        && !status.block_available
        && status.watermark.is_none_or(|(height, _)| height == 0)
    {
        warn!(
            target: "neo", tip, %hash,
            "NCSP snapshot ends at an unexecuted anchor. ApplicationLogs history starts with the next executed block"
        );
        return Ok(());
    }
    if let Some((height, stored_hash)) = status.watermark {
        ensure!(
            height == tip && stored_hash == hash,
            "Stored log cursor is {height} ({stored_hash})"
        );
    }
    ensure!(
        status.block_available,
        "Tip block log is missing or unreadable"
    );
    if let Some(tx) = status.missing_transaction {
        anyhow::bail!("Tip transaction log {tx} is missing or unreadable");
    }
    if status.watermark.is_none() {
        warn!(
            target: "neo", tip, %hash,
            "ApplicationLogs has readable tip receipts but no height cursor. Verify scanner history independently"
        );
    }
    Ok(())
}

/// Alignment state of one derived subsystem cursor relative to `MainChain`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CursorStatus {
    /// Subsystem cursor matches `MainChain` height exactly.
    Aligned,
    /// Subsystem cursor lags behind `MainChain`. Some indexes need offline recovery.
    Behind { lag: u32 },
    /// Subsystem cursor is strictly ahead of `MainChain` (torn-write / crash skew).
    Ahead { excess: u32 },
    /// No persisted cursor exists yet.
    Missing,
}

/// Evaluation entry for one subsystem cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WatermarkEntry {
    pub(crate) name: &'static str,
    pub(crate) height: Option<u32>,
    pub(crate) status: CursorStatus,
}

/// Aggregated multi-store watermark report computed at node startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WatermarkReport {
    pub(crate) ledger_tip: u32,
    pub(crate) safe_common_height: u32,
    pub(crate) has_critical_skew: bool,
    pub(crate) entries: Vec<WatermarkEntry>,
}

/// Pure classifier comparing subsystem cursors against `ledger_tip`.
#[must_use]
pub(crate) fn evaluate_watermarks(
    ledger_tip: u32,
    cursors: &[(&'static str, Option<u32>)],
) -> WatermarkReport {
    let mut safe_common_height = ledger_tip;
    let mut has_critical_skew = false;
    let mut entries = Vec::with_capacity(cursors.len());

    for &(name, maybe_height) in cursors {
        let status = match maybe_height {
            None => CursorStatus::Missing,
            Some(h) if h == ledger_tip => CursorStatus::Aligned,
            Some(h) if h < ledger_tip => {
                safe_common_height = safe_common_height.min(h);
                CursorStatus::Behind {
                    lag: ledger_tip - h,
                }
            }
            Some(h) => {
                has_critical_skew = true;
                CursorStatus::Ahead {
                    excess: h - ledger_tip,
                }
            }
        };
        entries.push(WatermarkEntry {
            name,
            height: maybe_height,
            status,
        });
    }

    WatermarkReport {
        ledger_tip,
        safe_common_height,
        has_critical_skew,
        entries,
    }
}

/// Inspects live `MainChain`, `StateRoot`, and `ApplicationLogs` cursors at
/// startup and emits structured alignment diagnostics.
pub(crate) fn log_startup_watermarks(
    system: &NeoSystem,
    app_logs: Option<&ApplicationLogsService>,
) -> WatermarkReport {
    let ledger_tip = system.current_block_index();
    let state_root_index = system
        .state_store()
        .ok()
        .flatten()
        .and_then(|s| s.local_root_index_opt());
    // The startup service has already read the persisted cursor, before any import.
    let app_logs_height = app_logs.and_then(ApplicationLogsService::last_indexed_height);

    let mut cursors: Vec<(&'static str, Option<u32>)> = Vec::with_capacity(2);
    if system.state_store().ok().flatten().is_some() {
        cursors.push(("StateRoot", state_root_index));
    }
    if app_logs.is_some() {
        cursors.push(("ApplicationLogs", app_logs_height));
    }

    let report = evaluate_watermarks(ledger_tip, &cursors);
    if report.entries.is_empty() {
        return report;
    }

    if report.has_critical_skew {
        error!(
            target: "neo",
            ledger_tip = report.ledger_tip,
            safe_common_height = report.safe_common_height,
            entries = ?report.entries,
            "a derived store is ahead of MainChain. Check storage paths and matching backups before use"
        );
    } else if report.entries.iter().any(|e| {
        matches!(
            e.status,
            CursorStatus::Behind { .. } | CursorStatus::Missing
        )
    }) {
        warn!(
            target: "neo",
            ledger_tip = report.ledger_tip,
            safe_common_height = report.safe_common_height,
            entries = ?report.entries,
            "derived store cursor is missing or behind MainChain. Verify index coverage before serving history"
        );
    } else {
        info!(
            target: "neo",
            ledger_tip = report.ledger_tip,
            entries = ?report.entries,
            "reported store heights agree with MainChain"
        );
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_storage::persistence::providers::MemoryStore;

    fn attach_indexes(
        system: &NeoSystem,
    ) -> (Arc<ApplicationLogsService>, Arc<TokensTrackerService>) {
        let network = system.settings().network;
        let logs = Arc::new(ApplicationLogsService::new(
            neo_rpc_server::application_logs::ApplicationLogsSettings {
                enabled: true,
                network,
                ..Default::default()
            },
            Arc::new(MemoryStore::new()),
        ));
        let tokens = Arc::new(TokensTrackerService::new(
            neo_rpc_server::tokens_tracker::TokensTrackerSettings {
                network,
                ..Default::default()
            },
            Arc::new(MemoryStore::new()),
        ));
        system
            .add_service::<ApplicationLogsService, _>(logs.clone())
            .unwrap();
        system
            .add_service::<TokensTrackerService, _>(tokens.clone())
            .unwrap();
        (logs, tokens)
    }

    #[tokio::test]
    async fn required_indexes_check_only_locally_restored_persistent_state_reads() {
        use neo_system::snapshot_history::SnapshotHistory;
        use serde_json::json;

        let system = NeoSystem::new(neo_protocol::ProtocolSettings::testnet(), None, None).unwrap();
        let (logs, tokens) = attach_indexes(&system);
        let mut block = neo_protocol::payloads::Block::new();
        block.header.set_index(1);
        block.header.set_prev_hash(system.genesis_block().hash());
        let hash = block.hash();
        let mut ledger = system.context().store_snapshot_cache();
        LedgerContract::new()
            .persist_empty_block_fast(ledger.data_cache(), &block.header, &hash)
            .unwrap();
        ledger.try_commit().unwrap();
        drop(ledger);
        logs.commit_external_batch(logs.encode_block_logs(&block, &[]).unwrap(), (1, hash))
            .unwrap();
        tokens
            .commit_external_deltas_with_tip(Default::default(), 1, Some(hash))
            .unwrap();

        let install = |reads| {
            let history = json!({
                "version": 4, "network": system.settings().network, "height": 1,
                "block_hash": hash.to_string(), "state_root": UInt256::zero().to_string(),
                "ledger_from": 1, "full_state": true, "state_reads": reads,
                "source": {
                    "snapshot_id": "01".repeat(32), "package_sha256": "02".repeat(32),
                    "operator_key_sha256": "03".repeat(32), "contract_state_sha256": "04".repeat(32),
                    "contract_state_rows": 1,
                    "indexes": {"state_reads": {"rows": 1, "sha256": "05".repeat(32)}}
                }
            });
            let mut cache = system.context().store_snapshot_cache();
            cache
                .try_update(
                    SnapshotHistory::key(),
                    neo_storage::StorageItem::from_bytes(serde_json::to_vec(&history).unwrap()),
                )
                .unwrap();
            cache.try_commit().unwrap();
        };
        let check = |role| check_required_indexes(&system, Some(role));
        let reads = system.state_reads();
        let restored = json!({"persistent":true});
        install(restored.clone());
        check(NodeRole::Archive).unwrap(); // Disabled on this restart.
        reads.set_enabled(true);
        check(NodeRole::Archive).unwrap(); // Memory-only.
        reads.set_persistent_store(Arc::new(MemoryStore::new()));
        install(serde_json::Value::Null);
        check(NodeRole::Exchange).unwrap(); // Only the source had this index.

        install(restored);
        for role in [NodeRole::Archive, NodeRole::Exchange] {
            assert!(check(role).unwrap_err().to_string().contains("StateReads"));
        }
        reads.commit_empty_blocks([1]);
        check(NodeRole::Archive).unwrap();
        check(NodeRole::Exchange).unwrap();
        reads.commit_empty_blocks([2]);
        assert!(
            check(NodeRole::Exchange)
                .unwrap_err()
                .to_string()
                .contains("StateReads")
        );
        check(NodeRole::Consensus).unwrap();
        system.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn fresh_ledger_refuses_each_reused_plugin_before_genesis_for_any_role() {
        for populated in ["ApplicationLogs", "TokensTracker", "StateReads"] {
            let settings = neo_protocol::ProtocolSettings::testnet();
            let system =
                NeoSystem::new_with_state_service_deferring_genesis(settings, None, None, None)
                    .unwrap();
            prepare_required_indexes(&system, None).unwrap();
            let (logs, tokens) = attach_indexes(&system);
            let reads = system.state_reads();
            reads.set_enabled(true);
            reads.set_persistent_store(Arc::new(MemoryStore::new()));
            prepare_required_indexes(&system, Some(NodeRole::Exchange)).unwrap();

            let mut block = neo_protocol::payloads::Block::new();
            block.header.set_index(6);
            let hash = block.hash();
            match populated {
                "ApplicationLogs" => {
                    let records = logs.encode_block_logs(&block, &[]).unwrap();
                    logs.commit_external_batch(records, (6, hash)).unwrap();
                }
                "TokensTracker" => tokens
                    .commit_external_deltas_with_tip(Default::default(), 6, Some(hash))
                    .unwrap(),
                // No per-block records. The range table alone belongs to another ledger.
                _ => reads.commit_range_batch(0, 6, vec![]).unwrap(),
            }
            for role in [
                None,
                Some(NodeRole::Full),
                Some(NodeRole::Rpc),
                Some(NodeRole::Exchange),
                Some(NodeRole::Archive),
            ] {
                let err = prepare_required_indexes(&system, role).unwrap_err();
                assert!(
                    format!("{err:#}").contains(&format!("nonempty {populated}")),
                    "{role:?}: {err:#}"
                );
            }
            assert!(!LedgerContract::new().contains_block(
                &system.try_read_snapshot().unwrap(),
                &system.genesis_block().hash()
            ));
            assert_eq!(
                logs.inspect_tip(6, &hash, &[]).unwrap().watermark,
                (populated == "ApplicationLogs").then_some((6, hash))
            );
            assert_eq!(
                tokens.try_persisted_height().unwrap(),
                (populated == "TokensTracker").then_some(6)
            );
            assert_eq!(
                reads.contiguous_completed_height(),
                (populated == "StateReads").then_some(6)
            );
        }
    }

    #[test]
    fn only_a_matching_ncsp_anchor_allows_a_missing_tip_log() {
        let logs = ApplicationLogsService::new(
            neo_rpc_server::application_logs::ApplicationLogsSettings {
                enabled: true,
                ..Default::default()
            },
            Arc::new(MemoryStore::new()),
        );
        let hash = UInt256::from([42; 32]);
        assert!(check_required_logs_index(9, hash, &[], None).is_err());
        assert!(check_required_logs_index(9, hash, &[], Some(&logs)).is_err());
        logs.record_ncsp_anchor(9, &hash).unwrap();
        check_required_logs_index(9, hash, &[], Some(&logs)).unwrap();
        assert!(check_required_logs_index(9, UInt256::zero(), &[], Some(&logs)).is_err());
        assert!(check_required_logs_index(10, hash, &[], Some(&logs)).is_err());
        logs.reset_store_after_rollback().unwrap();
        assert!(check_required_logs_index(9, hash, &[], Some(&logs)).is_err());
    }

    #[test]
    fn evaluate_watermarks_classifies_aligned_lagging_ahead_and_missing() {
        let aligned = evaluate_watermarks(100, &[("StateRoot", Some(100))]);
        assert!(!aligned.has_critical_skew);
        assert_eq!(aligned.safe_common_height, 100);
        assert_eq!(aligned.entries[0].status, CursorStatus::Aligned);

        let lagging =
            evaluate_watermarks(100, &[("StateRoot", Some(92)), ("ApplicationLogs", None)]);
        assert!(!lagging.has_critical_skew);
        assert_eq!(lagging.safe_common_height, 92);
        assert_eq!(lagging.entries[0].status, CursorStatus::Behind { lag: 8 });
        assert_eq!(lagging.entries[1].status, CursorStatus::Missing);

        let skewed = evaluate_watermarks(
            100,
            &[("StateRoot", Some(103)), ("ApplicationLogs", Some(99))],
        );
        assert!(skewed.has_critical_skew);
        assert_eq!(skewed.safe_common_height, 99);
        assert_eq!(skewed.entries[0].status, CursorStatus::Ahead { excess: 3 });
        assert_eq!(skewed.entries[1].status, CursorStatus::Behind { lag: 1 });
    }
}
