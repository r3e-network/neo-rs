//! Startup multi-store watermark reconciliation (`MainChain` vs `StateRoot` vs `ApplicationLogs`).
//!
//! `StaticFileStore` already truncates uncommitted trailing bytes against the
//! atomic `MDBX` `StaticFileHead` on open. This module inspects the logical
//! block-height cursors across the node's stores at startup, surfaces lagging
//! asynchronous pipelines, and flags critical ahead-of-ledger skew caused by
//! power loss or torn writes without silently deleting persisted chain data.

use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_system::NeoSystem;
use tracing::{error, info, warn};

/// Alignment state of one derived subsystem cursor relative to `MainChain`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CursorStatus {
    /// Subsystem cursor matches `MainChain` height exactly.
    Aligned,
    /// Subsystem cursor lags behind `MainChain` (will replay forward).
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
    let app_logs_height = app_logs.and_then(|svc| svc.watermark().map(|(h, _)| h));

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
            "multi-store watermark skew detected: a derived store is ahead of MainChain (inspect backups or run `rebuild-mpt` before validator signing)"
        );
    } else if report
        .entries
        .iter()
        .any(|e| matches!(e.status, CursorStatus::Behind { .. }))
    {
        warn!(
            target: "neo",
            ledger_tip = report.ledger_tip,
            safe_common_height = report.safe_common_height,
            entries = ?report.entries,
            "derived store watermark lags MainChain; background catch-up / journal replay required"
        );
    } else {
        info!(
            target: "neo",
            ledger_tip = report.ledger_tip,
            entries = ?report.entries,
            "multi-store watermarks aligned"
        );
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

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
