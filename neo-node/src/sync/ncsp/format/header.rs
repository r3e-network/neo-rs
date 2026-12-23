//! Fixed NCSP file header and epoch state-root anchor.

use super::constants::*;
use anyhow::{Context, Result, bail};
use neo_cryptography::Crypto;
use neo_primitives::codec::compression::{CompressionAlgorithm, compress_zstd_level, decompress};
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::UnsignedHeader;
use neo_protocol::payloads::{Block, Header, Transaction};
use neo_protocol::witness::Witness;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

/// Fixed 20-byte `NCSP v1` file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NcspFileHeader {
    pub(crate) version: u8,
    pub(crate) flags: u8,
    pub(crate) manifest_uncompressed_len: u32,
    pub(crate) manifest_compressed_len: u32,
    pub(crate) manifest_sha256_prefix4: [u8; 4],
}

impl NcspFileHeader {
    pub(crate) fn encode(self) -> [u8; NCSP_HEADER_SIZE] {
        let mut buf = [0u8; NCSP_HEADER_SIZE];
        buf[0..4].copy_from_slice(&NCSP_MAGIC);
        buf[4] = self.version;
        buf[5] = self.flags;
        // bytes 6..8 reserved = 0
        buf[8..12].copy_from_slice(&self.manifest_uncompressed_len.to_le_bytes());
        buf[12..16].copy_from_slice(&self.manifest_compressed_len.to_le_bytes());
        buf[16..20].copy_from_slice(&self.manifest_sha256_prefix4);
        buf
    }

    pub(crate) fn decode(buf: &[u8; NCSP_HEADER_SIZE]) -> Result<Self> {
        if buf[0..4] != NCSP_MAGIC {
            bail!("invalid NCSP magic bytes (expected 'NCSP')");
        }
        let version = buf[4];
        if version != NCSP_VERSION && version != NCSP_VERSION_V2 {
            bail!(
                "unsupported NCSP version {version} (expected {NCSP_VERSION} or {NCSP_VERSION_V2})"
            );
        }
        let flags = buf[5];
        if buf[6] != 0 || buf[7] != 0 {
            bail!("non-zero reserved bytes in NCSP header");
        }
        let manifest_uncompressed_len = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let manifest_compressed_len = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        if manifest_uncompressed_len as usize > MAX_FRAME_UNCOMPRESSED_BYTES
            || manifest_compressed_len as usize > MAX_FRAME_UNCOMPRESSED_BYTES
        {
            bail!("NCSP manifest size exceeds {MAX_FRAME_UNCOMPRESSED_BYTES} byte limit");
        }
        let mut manifest_sha256_prefix4 = [0u8; 4];
        manifest_sha256_prefix4.copy_from_slice(&buf[16..20]);
        Ok(Self {
            version,
            flags,
            manifest_uncompressed_len,
            manifest_compressed_len,
            manifest_sha256_prefix4,
        })
    }
}

/// Optional `StateRoot` checkpoint anchor embedded in Section 1 manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EpochRootAnchor {
    pub(crate) height: u32,
    pub(crate) root_hash: UInt256,
    pub(crate) witness: Option<Witness>,
}
