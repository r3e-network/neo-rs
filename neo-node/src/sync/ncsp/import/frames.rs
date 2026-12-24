//! Frame readers for `NCSP v1` sections 2 and 3.

use super::super::format::{
    AncientRecord, MAX_FRAME_UNCOMPRESSED_BYTES, TRACEABLE_FRAME_BLOCKS, TraceableFrameData,
    decode_ancient_records, decompress_payload, sha256_prefix4,
};
use anyhow::{Result, bail};
use neo_cryptography::Crypto;
use std::io::Read;

pub(super) fn read_u32_le(r: &mut impl Read) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

pub(super) fn read_section2_frame(r: &mut impl Read) -> Result<Vec<AncientRecord>> {
    let _first = read_u32_le(r)?;
    let _last = read_u32_le(r)?;
    let uncomp_len = read_u32_le(r)? as usize;
    let comp_len = read_u32_le(r)? as usize;
    if uncomp_len > MAX_FRAME_UNCOMPRESSED_BYTES || comp_len > MAX_FRAME_UNCOMPRESSED_BYTES {
        bail!("Section 2 frame exceeds {MAX_FRAME_UNCOMPRESSED_BYTES} byte limit");
    }
    let mut tag = [0u8; 4];
    r.read_exact(&mut tag)?;
    let mut compressed = vec![0u8; comp_len];
    r.read_exact(&mut compressed)?;
    if sha256_prefix4(&compressed) != tag {
        bail!("Section 2 frame SHA-256 tag mismatch");
    }
    let raw = decompress_payload(&compressed, uncomp_len)?;
    decode_ancient_records(&raw)
}

pub(super) fn read_section3_frame(r: &mut impl Read) -> Result<TraceableFrameData> {
    let frame_start_height = read_u32_le(r)?;
    let frame_block_count = read_u32_le(r)?;
    if frame_block_count == 0 || frame_block_count > TRACEABLE_FRAME_BLOCKS * 2 {
        bail!("Section 3 frame block count {frame_block_count} out of bounds");
    }
    let mut expected_digest = [0u8; 32];
    r.read_exact(&mut expected_digest)?;
    let nonce_bytes_len = (frame_block_count as usize) * 8;
    let mut raw_nonces_bytes = vec![0u8; nonce_bytes_len];
    r.read_exact(&mut raw_nonces_bytes)?;
    let cols_uncomp_len = read_u32_le(r)? as usize;
    let cols_comp_len = read_u32_le(r)? as usize;
    if cols_uncomp_len > MAX_FRAME_UNCOMPRESSED_BYTES
        || cols_comp_len > MAX_FRAME_UNCOMPRESSED_BYTES
    {
        bail!("Section 3 columns exceed {MAX_FRAME_UNCOMPRESSED_BYTES} byte limit");
    }
    let mut compressed_cols = vec![0u8; cols_comp_len];
    r.read_exact(&mut compressed_cols)?;

    let mut hash_input = Vec::with_capacity(raw_nonces_bytes.len() + compressed_cols.len());
    hash_input.extend_from_slice(&raw_nonces_bytes);
    hash_input.extend_from_slice(&compressed_cols);
    let actual_digest = Crypto::sha256(&hash_input);
    if actual_digest != expected_digest {
        bail!("Section 3 frame SHA-256 digest mismatch at height {frame_start_height}");
    }

    let mut raw_nonces = Vec::with_capacity(frame_block_count as usize);
    for &chunk in raw_nonces_bytes.as_chunks::<8>().0 {
        raw_nonces.push(u64::from_le_bytes(chunk));
    }
    let raw_cols = decompress_payload(&compressed_cols, cols_uncomp_len)?;
    TraceableFrameData::decode_columns(frame_start_height, frame_block_count, raw_nonces, &raw_cols)
}
