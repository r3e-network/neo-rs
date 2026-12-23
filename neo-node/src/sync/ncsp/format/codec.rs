//! Shared NCSP compression, hashing, and integer helpers.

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

pub(crate) fn zigzag_encode(val: i64) -> u64 {
    ((val << 1) ^ (val >> 63)) as u64
}

#[inline]
pub(crate) fn zigzag_decode(val: u64) -> i64 {
    ((val >> 1) as i64) ^ (-((val & 1) as i64))
}

#[inline]
pub(crate) fn sha256_prefix4(data: &[u8]) -> [u8; 4] {
    let digest = Crypto::sha256(data);
    [digest[0], digest[1], digest[2], digest[3]]
}

pub(crate) fn read_uint256(r: &mut MemoryReader) -> Result<UInt256> {
    let bytes = r.read_bytes(UInt256::LENGTH)?;
    UInt256::from_bytes(&bytes).map_err(|e| anyhow::anyhow!("invalid UInt256: {e}"))
}

pub(crate) fn read_uint160(r: &mut MemoryReader) -> Result<UInt160> {
    let bytes = r.read_bytes(UInt160::LENGTH)?;
    UInt160::from_bytes(&bytes).map_err(|e| anyhow::anyhow!("invalid UInt160: {e}"))
}

pub(crate) fn compress_payload(data: &[u8], level: i32) -> Result<Vec<u8>> {
    compress_zstd_level(data, level).map_err(|e| anyhow::anyhow!("zstd compress failed: {e}"))
}

pub(crate) fn decompress_payload(compressed: &[u8], expected_uncomp_len: usize) -> Result<Vec<u8>> {
    if expected_uncomp_len > MAX_FRAME_UNCOMPRESSED_BYTES {
        bail!(
            "NCSP frame uncompressed size {expected_uncomp_len} exceeds limit {MAX_FRAME_UNCOMPRESSED_BYTES}"
        );
    }
    let out = decompress(compressed, CompressionAlgorithm::Zstd, expected_uncomp_len)
        .map_err(|e| anyhow::anyhow!("zstd decompress failed: {e}"))?;
    if out.len() != expected_uncomp_len {
        bail!(
            "NCSP frame decompressed length mismatch: got {}, expected {expected_uncomp_len}",
            out.len()
        );
    }
    Ok(out)
}
