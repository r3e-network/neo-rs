//! Fixed `NCSP v3` file header and state-root anchor.

use super::constants::*;
use anyhow::{Result, bail};
use neo_primitives::UInt256;
use neo_protocol::witness::Witness;

/// Fixed 20-byte `NCSP v3` file header.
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

    pub(super) fn decode(
        buf: &[u8; NCSP_HEADER_SIZE],
        layout: super::ImportLayout,
    ) -> Result<Self> {
        if buf[0..4] != NCSP_MAGIC {
            bail!("invalid NCSP magic bytes (expected 'NCSP')");
        }
        let version = buf[4];
        if version != layout.version() {
            bail!(
                "unsupported NCSP version {version} (expected NCSP v{} for this source)",
                layout.version()
            );
        }
        let flags = buf[5];
        if flags != 0 {
            bail!("unsupported non-zero NCSP v3 header flags {flags:#04x}");
        }
        if buf[6] != 0 || buf[7] != 0 {
            bail!("non-zero reserved bytes in NCSP v3 header");
        }
        let manifest_uncompressed_len = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let manifest_compressed_len = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        if manifest_uncompressed_len as usize > MAX_FRAME_UNCOMPRESSED_BYTES
            || manifest_compressed_len as usize > MAX_FRAME_UNCOMPRESSED_BYTES
        {
            bail!("NCSP v3 manifest size exceeds {MAX_FRAME_UNCOMPRESSED_BYTES} byte limit");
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

/// `StateRoot` checkpoint anchor embedded in the `NCSP v3` Section 1 manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EpochRootAnchor {
    pub(crate) height: u32,
    pub(crate) root_hash: UInt256,
    pub(crate) witness: Option<Witness>,
}
