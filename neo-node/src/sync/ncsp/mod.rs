//! `NCSP v3` (`Neo Compact Verifiable Sync Package`, `.ncsp`) format, exporter, and importer.
//!
//! Combines:
//! - **Section 1**: `NcspV3Manifest` with cutoff and tip headers, committee-signed
//!   `StateRoot` anchors, traceable ledger anchor bounds, and record counts;
//! - **Section 4**: Prefix-delta + Zstd frames of live plain contract state at
//!   `cutoff_height` (verified by rebuilding the MPT in parallel and asserting
//!   `rebuilt_root == cutoff_state_root`);
//! - **Section 5**: Columnar traceable-window headers, unsigned transactions,
//!   historical transaction hashes, and conflict stubs at `cutoff_height`;
//! - **Section 6**: Optional untrusted non-native NEP-17/NEP-11 holder hints
//!   at `cutoff_height` (zero amounts; re-verified locally in NeoVM);
//! - **Section 7**: Optional full replayable tail blocks `cutoff_height + 1 ..= tip_height`
//!   (omitted when `cutoff_height == tip_height` for a single-store state snapshot).

pub(crate) mod detached_signature;
pub(crate) mod external_roots;
mod format;
mod history;
mod oracle;
pub(crate) mod published_trust;
pub(crate) mod signing_command;
pub(crate) mod signing_key;
mod state_snapshot;
mod v3;
mod verify;
mod window_codec;

#[cfg(test)]
mod tests;

pub(in crate::sync) use format::ImportLayout;
pub(crate) use format::{
    DEFAULT_ZSTD_LEVEL, is_ncsp_file, peek_ncsp_version, verify_ncsp_file_header,
};
pub(crate) use state_snapshot::{has_incomplete_ncsp_import, set_trusted_state_root};
#[cfg(test)]
pub(crate) use v3::ImportNcspSummary;
pub(in crate::sync) use v3::import_downloaded_ncsp;
pub(crate) use v3::{ExportNcspV3Options, export_ncsp_v3, import_ncsp_v3 as import_ncsp_file};
#[cfg(test)]
pub(crate) use v3::{TokenHintStandard, TokenHolderHint};

/// Emit completed phases before RPC or the admin server starts. These fields
/// contain no paths, URLs or transaction data and can be compared across runs.
fn finish_stage(started: &mut std::time::Instant, stage: &'static str) {
    let now = std::time::Instant::now();
    let elapsed_ms = now.duration_since(*started).as_secs_f64() * 1_000.0;
    *started = now;
    tracing::info!(target: "neo::ncsp", stage, elapsed_ms, "NCSP stage complete");
}
