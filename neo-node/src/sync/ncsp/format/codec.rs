//! Shared `NCSP v3` compression, hashing, and primitive helpers.

use super::constants::*;
use anyhow::{Result, bail};
use neo_cryptography::Crypto;
use neo_primitives::UInt256;
use neo_primitives::codec::MemoryReader;
use neo_primitives::codec::compression::{CompressionAlgorithm, compress_zstd_level, decompress};

#[inline]
pub(crate) fn sha256_prefix4(data: &[u8]) -> [u8; 4] {
    let digest = Crypto::sha256(data);
    [digest[0], digest[1], digest[2], digest[3]]
}

pub(crate) fn read_uint256(r: &mut MemoryReader) -> Result<UInt256> {
    let bytes = r.read_bytes(UInt256::LENGTH)?;
    UInt256::from_bytes(&bytes).map_err(|e| anyhow::anyhow!("invalid UInt256: {e}"))
}

pub(crate) fn compress_payload(data: &[u8], level: i32) -> Result<Vec<u8>> {
    compress_zstd_level(data, level).map_err(|e| anyhow::anyhow!("zstd compress failed: {e}"))
}

pub(crate) fn decompress_payload(compressed: &[u8], expected_uncomp_len: usize) -> Result<Vec<u8>> {
    if expected_uncomp_len > MAX_FRAME_UNCOMPRESSED_BYTES {
        bail!(
            "NCSP v3 frame uncompressed size {expected_uncomp_len} exceeds limit {MAX_FRAME_UNCOMPRESSED_BYTES}"
        );
    }
    let out = decompress(compressed, CompressionAlgorithm::Zstd, expected_uncomp_len)
        .map_err(|e| anyhow::anyhow!("zstd decompress failed: {e}"))?;
    if out.len() != expected_uncomp_len {
        bail!(
            "NCSP v3 frame decompressed length mismatch: got {}, expected {expected_uncomp_len}",
            out.len()
        );
    }
    Ok(out)
}
