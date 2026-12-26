//! Prefix-compressed key-value frames for `NCSP v3`.

use crate::sync::ncsp::format::{
    MAX_FRAME_UNCOMPRESSED_BYTES, STATE_FRAME_RECORDS, compress_payload, sha256_prefix4,
};
use anyhow::{Result, bail};
use neo_primitives::codec::{BinaryWriter, MemoryReader};
use std::fs::File;
use std::io::{BufWriter, Write};

/// Calculates the common prefix length between two byte slices.
/// Optimized for sequential key access patterns common in Neo state data.
#[inline]
pub(super) fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let len = a.len().min(b.len());
    for i in 0..len {
        if a[i] != b[i] {
            return i;
        }
    }
    len
}

pub(super) fn encode_kv_records(records: &[(Vec<u8>, Vec<u8>)]) -> Result<Vec<u8>> {
    let mut bw = BinaryWriter::with_capacity(records.len().saturating_mul(64));
    let mut prev: &[u8] = &[];
    for (key, value) in records {
        if key.len() > u16::MAX as usize || value.len() > MAX_FRAME_UNCOMPRESSED_BYTES {
            bail!("NCSP v3 record exceeds size limit");
        }
        let prefix = common_prefix_len(prev, key);
        bw.write_var_uint(key.len() as u64)?;
        bw.write_var_uint(prefix as u64)?;
        bw.write_bytes(&key[prefix..])?;
        bw.write_var_uint(value.len() as u64)?;
        bw.write_bytes(value)?;
        prev = key;
    }
    Ok(bw.into_bytes())
}

pub(in crate::sync::ncsp) fn decode_kv_records(
    raw: &[u8],
    expect_ascending_after: Option<&[u8]>,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut r = MemoryReader::new(raw);
    let mut out = Vec::new();
    let mut prev = expect_ascending_after.unwrap_or(&[]).to_vec();
    let mut first = expect_ascending_after.is_none();
    while r.position() < raw.len() {
        let key_len = r.read_var_uint()? as usize;
        let prefix = r.read_var_uint()? as usize;
        if key_len == 0 || key_len > 1024 || prefix > key_len || prefix > prev.len() {
            bail!("NCSP v3 record has an invalid key prefix");
        }
        let suffix = r.read_bytes(key_len - prefix)?;
        let mut key = prev[..prefix].to_vec();
        key.extend_from_slice(&suffix);
        if key.len() != key_len {
            bail!("NCSP v3 record key length mismatch");
        }
        if !first && key.as_slice() <= prev.as_slice() {
            bail!("NCSP v3 keys are not strictly ascending");
        }
        let value_len = r.read_var_uint()? as usize;
        if value_len > MAX_FRAME_UNCOMPRESSED_BYTES {
            bail!("NCSP v3 value exceeds size limit");
        }
        let value = r.read_bytes(value_len)?;
        prev = key.clone();
        first = false;
        out.push((key, value));
    }
    Ok(out)
}

pub(in crate::sync::ncsp) fn write_frame(
    writer: &mut BufWriter<File>,
    tag: u8,
    kind: u8,
    raw: &[u8],
    zstd_level: i32,
) -> Result<u64> {
    if raw.len() > MAX_FRAME_UNCOMPRESSED_BYTES {
        bail!("NCSP v3 frame exceeds {MAX_FRAME_UNCOMPRESSED_BYTES} bytes");
    }
    let compressed = compress_payload(raw, zstd_level)?;
    let digest = sha256_prefix4(&compressed);
    writer.write_all(&[tag, kind])?;
    writer.write_all(&(raw.len() as u32).to_le_bytes())?;
    writer.write_all(&(compressed.len() as u32).to_le_bytes())?;
    writer.write_all(&digest)?;
    writer.write_all(&compressed)?;
    Ok((2 + 8 + 4 + compressed.len()) as u64)
}

pub(in crate::sync::ncsp) fn write_kv_frames(
    writer: &mut BufWriter<File>,
    tag: u8,
    kind: u8,
    records: &[(Vec<u8>, Vec<u8>)],
    zstd_level: i32,
) -> Result<u64> {
    use super::constants::SECTION_FRAME_SOFT_BYTES;

    let mut written = 0u64;
    let mut start = 0usize;
    while start < records.len() {
        let mut end = start;
        let mut est_bytes = 8usize;
        while end < records.len() && end - start < STATE_FRAME_RECORDS {
            let (ref key, ref value) = records[end];
            // Upper bound on prefix-delta record overhead (varints + key + value).
            let rec_bytes = 24usize
                .saturating_add(key.len())
                .saturating_add(value.len());
            if end > start && est_bytes.saturating_add(rec_bytes) > SECTION_FRAME_SOFT_BYTES {
                break;
            }
            est_bytes = est_bytes.saturating_add(rec_bytes);
            end += 1;
        }
        let raw = encode_kv_records(&records[start..end])?;
        written += write_frame(writer, tag, kind, &raw, zstd_level)?;
        start = end;
    }
    Ok(written)
}
