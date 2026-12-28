//! Binary wire specification and codecs for `NCSP v3` packages.

mod codec;
mod constants;
mod header;
mod manifest_v3;
mod package_io;

pub(crate) use codec::{compress_payload, decompress_payload, sha256_prefix4};
pub(crate) use constants::*;
pub(crate) use header::EpochRootAnchor;
pub(crate) use manifest_v3::{CutoffManifest, NcspV3Manifest};
pub(super) use package_io::read_manifest;
#[cfg(test)]
pub(crate) use package_io::read_v3_manifest;
pub(crate) use package_io::{
    is_ncsp_file, peek_ncsp_version, verify_ncsp_file_header, write_v3_manifest,
};

/// Only the default, signed MainNet catalog can select the published cutoff.
/// A local import, explicit URL or any later package must use the v3 layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sync) enum ImportLayout {
    V3,
    Mainnet15929943,
}

impl ImportLayout {
    pub(in crate::sync) const CUTOFF_HEIGHT: u32 = 15_929_943;
    pub(in crate::sync) const CUTOFF_SHA256: &str =
        "a6d0262e7c3fd3a2915788015589b8cb00d9506c8b3e818033c2b9ffa674facf";
    pub(in crate::sync) const CUTOFF_BYTES: u64 = 320_348_807;

    pub(in crate::sync) const fn version(self) -> u8 {
        match self {
            Self::V3 => NCSP_VERSION_V3,
            Self::Mainnet15929943 => 2,
        }
    }
}
