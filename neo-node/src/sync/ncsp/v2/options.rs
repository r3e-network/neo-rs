//! `NCSP v2` export options and report.

/// Options for an `NCSP v2` export.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExportNcspV2Options {
    /// Tip height to export. The export always starts from genesis state at this tip.
    pub(crate) tip: u32,
    /// Optional wider ledger window. Values below `MaxTraceableBlocks` are rejected.
    pub(crate) traceable_window: Option<u32>,
    /// Zstd level.
    pub(crate) zstd_level: i32,
}

/// Export report for an `NCSP v2` package.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExportNcspV2Report {
    pub(crate) tip_height: u32,
    pub(crate) anchor_window_start: u32,
    pub(crate) state_entries: u64,
    pub(crate) ledger_records: u64,
    pub(crate) window_blocks: u64,
    pub(crate) bytes_written: u64,
    pub(crate) elapsed_secs: f64,
}
