//! Zero-trust verifying streaming `NCSP v1` importer with coalesced mixed-batch commits.

mod frames;
mod replay;
mod verify;

pub(crate) use replay::import_ncsp_file;
#[cfg(test)]
pub(crate) use verify::verify_tip_state_root_witness;
pub(crate) use verify::{
    verify_tip_header_witness_with_snapshot, verify_tip_state_root_witness_with_snapshot,
};

/// Summary metrics returned by [`import_ncsp_file`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ImportNcspSummary {
    pub(crate) start_height: u32,
    pub(crate) final_height: u32,
    pub(crate) traceable_window_start: u32,
    pub(crate) ancient_empty_spans: u64,
    pub(crate) ancient_empty_blocks_folded: u64,
    pub(crate) ancient_tx_blocks: u64,
    pub(crate) traceable_empty_blocks_folded: u64,
    pub(crate) traceable_tx_blocks: u64,
    pub(crate) epoch_roots_verified: u64,
    pub(crate) tip_witness_verified: bool,
    pub(crate) elapsed_secs: f64,
}
