//! `NCSP v3` verifiable stateful fast-sync exporter and importer.
//!
//! Combines a cryptographically verified cutoff state snapshot at
//! `cutoff_height` with:
//! - Section 6: optional untrusted non-native NEP-17/NEP-11 holder hints at
//!   `cutoff_height` (zero trusted amounts; verified locally in NeoVM against
//!   the verified cutoff state),
//! - Section 7: optional full replayable blocks `cutoff_height + 1 ..= tip_height`,
//!   replayed through `NeoSystem` + dual-lane [`crate::sync::import_acc::parallel_replay::ParallelReplayCoordinator`]
//!   to produce authentic, cryptographically unforgeable `ApplicationLogs`,
//!   `TokensTracker` balances & bounded recent transfers, and `StateRoot(tip)`.
//!   When `cutoff_height == tip_height` (`tail_block_count == 0`), the package
//!   is a single-store state-first `NCSP v3` snapshot.

mod export;
pub(super) mod frame_reader;
pub(crate) mod hints;
mod import;
mod options;
#[cfg(test)]
pub(super) mod progress_tests;
mod tail_blocks;

pub(crate) use export::export_ncsp_v3;
#[cfg(test)]
pub(crate) use hints::{TokenHintStandard, TokenHolderHint};
pub(crate) use import::ImportNcspSummary;
pub(in crate::sync) use import::import_downloaded_ncsp;
pub(crate) use import::import_ncsp_v3;
pub(crate) use options::ExportNcspV3Options;
