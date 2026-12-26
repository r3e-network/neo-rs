//! Options and reports for `NCSP v3` verifiable stateful export.

use super::hints::TokenHolderHint;

/// Options for an `NCSP v3` stateful fast-sync export.
#[derive(Debug, Clone)]
pub(crate) struct ExportNcspV3Options {
    /// Cutoff height whose verified plain state + anchor window are embedded.
    pub(crate) cutoff_height: u32,
    /// Final tip height to export (`tip_height >= cutoff_height`; when equal,
    /// exports a pure state-first `NCSP v3` snapshot with zero tail blocks).
    pub(crate) tip_height: u32,
    /// Optional wider ledger anchor window at `cutoff_height` (defaults to
    /// `MaxTraceableBlocks` at `cutoff_height`).
    pub(crate) traceable_window: Option<u32>,
    /// Zstd compression level (`1..=22`).
    pub(crate) zstd_level: i32,
    /// Optional explicit non-native token holder hints at `cutoff_height`
    /// (zero amounts; importer re-verifies every hint in NeoVM against cutoff state).
    pub(crate) token_holder_hints: Vec<TokenHolderHint>,
}

/// Summary metrics returned by [`super::export_ncsp_v3`].
#[derive(Debug, Clone)]
pub(crate) struct ExportNcspV3Report {
    pub(crate) cutoff_height: u32,
    pub(crate) tip_height: u32,
    pub(crate) anchor_window_start: u32,
    pub(crate) cutoff_state_entries: u64,
    pub(crate) cutoff_ledger_records: u64,
    pub(crate) token_holder_hints: u64,
    pub(crate) tail_blocks: u64,
    pub(crate) bytes_written: u64,
    pub(crate) elapsed_secs: f64,
}
