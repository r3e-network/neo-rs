//! `NCSP v3` verifiable stateful fast-sync exporter and importer.
//!
//! Combines a cryptographically verified `NCSP v2` cutoff state snapshot at
//! `cutoff_height` with:
//! - Section 6: untrusted non-native NEP-17/NEP-11 holder hints at `cutoff_height`
//!   (zero trusted amounts; verified locally in NeoVM against the verified cutoff state),
//! - Section 7: full replayable blocks `cutoff_height + 1 ..= tip_height`, replayed
//!   through `NeoSystem` + dual-lane [`crate::sync::import_acc::parallel_replay::ParallelReplayCoordinator`]
//!   to produce authentic, cryptographically unforgeable `ApplicationLogs`,
//!   `TokensTracker` balances & bounded recent transfers, and `StateRoot(tip)`.

mod export;
pub(crate) mod hints;
mod import;
mod options;
mod tail_blocks;

pub(crate) use export::export_ncsp_v3;
#[cfg(test)]
pub(crate) use hints::{TokenHintStandard, TokenHolderHint};
pub(crate) use import::import_ncsp_v3;
pub(crate) use options::ExportNcspV3Options;
