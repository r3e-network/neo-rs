//! Binary wire specification and codecs for NCSP packages.

mod ancient_records;
mod codec;
mod constants;
mod header;
mod manifest_v1;
mod manifest_v2;
mod package_io;
mod traceable_frame;

pub(crate) use ancient_records::{decode_ancient_records, encode_ancient_records};
pub(crate) use codec::{
    compress_payload, decompress_payload, read_uint160, read_uint256, sha256_prefix4,
    zigzag_decode, zigzag_encode,
};
pub(crate) use constants::*;
pub(crate) use header::{EpochRootAnchor, NcspFileHeader};
pub(crate) use manifest_v1::{AncientRecord, NcspManifest};
pub(crate) use manifest_v2::NcspV2Manifest;
pub(crate) use package_io::{
    is_ncsp_file, peek_ncsp_version, read_manifest, read_v2_manifest, verify_ncsp_file_header,
    write_manifest, write_v2_manifest,
};
pub(crate) use traceable_frame::TraceableFrameData;
