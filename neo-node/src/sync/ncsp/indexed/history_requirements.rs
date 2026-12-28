//! Enforce receiver-selected history at the original snapshot height.
//! A matching signed file does not by itself imply continuous index coverage.
use super::chain;
use crate::config::RequiredHistory;
use anyhow::{Context, Result, ensure};
use neo_system::snapshot_history::SnapshotHistory;

fn covers(field: &str, requested: u32, first: u32, tip: u32) -> Result<()> {
    ensure!(
        (first..=tip).contains(&requested),
        "fast_sync.require_history.{field} requires height {requested}, available range is {first}..={tip}"
    );
    Ok(())
}

impl RequiredHistory {
    pub(super) fn check_services(self, logs: bool, reads: bool) -> Result<()> {
        self.validate()?;
        ensure!(
            logs || self.application_logs_from.is_none(),
            "fast_sync.require_history.application_logs_from requires ApplicationLogs on the receiver"
        );
        ensure!(
            reads || self.state_reads_from.is_none(),
            "fast_sync.require_history.state_reads_from requires persistent StateReads on the receiver"
        );
        Ok(())
    }

    // Manifest-only checks run before proof verification, external RPCs and
    // publication. Never trust log counts or a sender-supplied coverage claim.
    pub(super) fn check_manifest(self, h: &SnapshotHistory) -> Result<()> {
        if let Some(start) = self.ledger_from {
            covers("ledger_from", start, h.ledger_from, h.height)?;
        }
        if let Some(start) = self.transactions_from {
            // The compact window can retain a reconstructed transaction
            // without its original witnesses. Only require the executed tail.
            let first = h
                .compact_through
                .unwrap_or(0)
                .checked_add(1)
                .context("transactions_from requires a noncompact history interval")?;
            covers(
                "transactions_from",
                start,
                h.ledger_from.max(first),
                h.height,
            )?;
        }
        if let Some(start) = self.application_logs_from {
            let first = chain::first_log_height(h)
                .context("application_logs_from requires a checkable ApplicationLogs interval")?;
            covers("application_logs_from", start, first, h.height)?;
        }
        if let Some(start) = self.state_reads_from {
            ensure!(
                h.state_reads.as_ref().is_some_and(|r| r.persistent),
                "state_reads_from requires a persistent StateReads section"
            );
            covers("state_reads_from", start, 0, h.height)?;
        }
        Ok(())
    }

    // Only the audited R/S section can establish the last continuous run.
    // A total row count or the first interval can hide gaps in that run.
    pub(super) fn check_reads(self, h: &SnapshotHistory) -> Result<()> {
        if let Some(start) = self.state_reads_from {
            let coverage = h
                .state_reads
                .as_ref()
                .and_then(|r| r.coverage)
                .context("state_reads_from requires locally measured StateReads coverage")?;
            covers(
                "state_reads_from",
                start,
                coverage.continuous_from,
                h.height,
            )?;
        }
        Ok(())
    }

    // On restart use the receipt for the original height. Subsequent live
    // blocks and pruning cannot retroactively change what was installed.
    pub(super) fn check_installed(self, h: &SnapshotHistory) -> Result<()> {
        self.check_manifest(h)?;
        self.check_reads(h)?;
        if let Some(start) = self.application_logs_from {
            let first = h
                .application_logs
                .as_ref()
                .and_then(|l| l.verified_from)
                .context("application_logs_from requires locally checked receipts")?;
            covers("application_logs_from", start, first, h.height)?;
        }
        Ok(())
    }
}
