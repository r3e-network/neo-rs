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

/// Append a frame directly to the import's ordered state. The preceding key
/// belongs to the output, including across frames. On error the caller aborts
/// the entire import before it has opened a write transaction.
pub(in crate::sync::ncsp) fn decode_kv_records(
    raw: &[u8],
    out: &mut Vec<(Vec<u8>, Vec<u8>)>,
    declared_count: u64,
) -> Result<()> {
    let mut r = MemoryReader::new(raw);
    while r.position() < raw.len() {
        if out.len() as u64 >= declared_count {
            bail!("NCSP v3 cutoff state section exceeds manifest count");
        }
        let prev = out.last().map_or(&[][..], |(key, _)| key.as_slice());
        let key_len = usize::try_from(r.read_var_uint()?)?;
        let prefix = usize::try_from(r.read_var_uint()?)?;
        if key_len == 0 || key_len > 1024 || prefix > key_len || prefix > prev.len() {
            bail!("NCSP v3 record has an invalid key prefix");
        }
        let suffix = r.read_bytes_ref(key_len - prefix)?;
        let mut key = Vec::with_capacity(key_len);
        key.extend_from_slice(&prev[..prefix]);
        key.extend_from_slice(suffix);
        if key.as_slice() <= prev {
            bail!("NCSP v3 keys are not strictly ascending");
        }
        let value = r.read_var_bytes(MAX_FRAME_UNCOMPRESSED_BYTES)?;
        out.push((key, value));
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_frames_share_the_order_boundary_and_manifest_budget() {
        let entries = vec![
            (vec![0, 1, 2, 3], vec![]),
            (vec![0, 1, 2, 4], vec![5; 256]),
            (vec![1; 1024], vec![7]),
        ];
        let mut decoded = Vec::new();
        decode_kv_records(&[], &mut decoded, 0).unwrap();
        decode_kv_records(&encode_kv_records(&entries[..2]).unwrap(), &mut decoded, 3).unwrap();
        for range in [0..1, 1..2] {
            let frame = encode_kv_records(&entries[range]).unwrap();
            assert!(decode_kv_records(&frame, &mut decoded, 3).is_err());
            assert_eq!(decoded, entries[..2]);
        }
        let frame = encode_kv_records(&entries[2..]).unwrap();
        decode_kv_records(&frame, &mut decoded, 3).unwrap();
        assert_eq!(decoded, entries);
        let err = decode_kv_records(&[1, 0, 9, 0], &mut decoded, 3).unwrap_err();
        assert!(err.to_string().contains("exceeds manifest count"));
        assert_eq!(decoded, entries);
    }

    #[test]
    fn frame_decoding_checks_lengths_before_appending_the_record() {
        let mut out = Vec::new();
        for raw in [
            &[0, 0][..],                  // empty key
            &[1, 1, 0],                   // no prefix in first record
            &[2, 0, 3],                   // truncated key
            &[1, 0, 1, 2, 3],             // truncated value
            &[0xfd, 1, 4, 0],             // key of 1025 bytes
            &[0xff; 9],                   // length does not fit any permitted key
            &[1, 0, 1, 0xfe, 1, 0, 0, 4], // 64 MiB + 1
        ] {
            assert!(decode_kv_records(raw, &mut out, 1).is_err());
            assert!(out.is_empty());
        }
        decode_kv_records(&[2, 0, 8, 9, 0], &mut out, 2).unwrap();
        assert!(decode_kv_records(&[1, 2, 0], &mut out, 2).is_err());
        assert!(decode_kv_records(&[3, 3, 0], &mut out, 2).is_err());
        decode_kv_records(&[3, 2, 4, 0], &mut out, 2).unwrap();
        assert_eq!(out[1], (vec![8, 9, 4], vec![]));
    }
}
