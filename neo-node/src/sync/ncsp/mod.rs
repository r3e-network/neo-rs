//! `NCSP v1` (`Neo Compact Verifiable Sync Package`, `.ncsp`) format, exporter, and importer.
//!
//! Combines:
//! - **Section 1**: Cryptographic trust anchor & epoch `StateRoot` manifest (with optional
//!   slot reserved for a Phase-2 SP1 Groth16 empty-chain proof);
//! - **Section 2**: Ancient zero-empty-block event stream (`start_height .. traceable_window_start`),
//!   folding contiguous empty spans into 16-byte `EmptySpan` records and executing them in
//!   closed-form `O(M)` time;
//! - **Section 3**: Traceable window (`traceable_window_start ..= tip_height`) columnar residual
//!   self-verifying chain (~10.5B/empty block header residuals + raw incompressible nonces),
//!   authenticated end-to-end by a continuous single-`SHA256` recurrence terminating at the
//!   consensus-signed `tip_header`.

pub(crate) mod detached_signature;
mod export;
pub(crate) mod external_roots;
mod format;
mod import;
pub(crate) mod published_trust;
pub(crate) mod signing_command;
pub(crate) mod signing_key;
mod v2;
mod v3;
mod window_codec;
mod zk_verifier;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use export::ExportNcspReport;
pub(crate) use export::{ExportNcspOptions, export_ncsp_range};
pub(crate) use format::{
    DEFAULT_EPOCH_INTERVAL, DEFAULT_ZSTD_LEVEL, is_ncsp_file, peek_ncsp_version,
    verify_ncsp_file_header,
};
#[cfg(test)]
pub(crate) use import::ImportNcspSummary;
pub(crate) use import::import_ncsp_file;
pub(crate) use v2::{ExportNcspV2Options, export_ncsp_v2, set_trusted_state_root};
pub(crate) use v3::{ExportNcspV3Options, export_ncsp_v3};
#[cfg(test)]
pub(crate) use v3::{TokenHintStandard, TokenHolderHint};
