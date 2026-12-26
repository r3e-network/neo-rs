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
pub(crate) use package_io::{
    is_ncsp_file, peek_ncsp_version, read_v3_manifest, verify_ncsp_file_header, write_v3_manifest,
};
