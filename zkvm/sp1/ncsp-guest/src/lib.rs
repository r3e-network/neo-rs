//! Verify a bounded NCSI v1 contract-state frame and produce its NCSJ journal.
//! The caller must independently anchor the network, genesis, height, tip and
//! state root. This guest checks only the supplied rows against that root.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;
use neo_zk_guest::mpt::{MAX_VALUE_LENGTH, MptNode, WitnessNodeStore, put_node};
use sha2::{Digest, Sha256};

// The native TemporaryStorage expiry index wraps the contract's 64-byte key.
// This proof covers raw MPT bytes. The importing node checks protocol activation.
const MAX_KEY_BYTES: u32 = 4 + 1 + 8 + 4 + 64;
const HEADER_LEN: usize = 120;
const MAX_INPUT: usize = 8 * 1024 * 1024;
const MAX_ROWS: u64 = 8192;
const DOMAIN: &[u8] = b"neo-rs:NCSP:contract-state:v1\0";

fn take<'a>(cursor: &mut &'a [u8], len: usize) -> Result<&'a [u8], &'static str> {
    let (bytes, rest) = cursor.split_at_checked(len).ok_or("truncated NCSI frame")?;
    *cursor = rest;
    Ok(bytes)
}

fn read_u32(cursor: &mut &[u8]) -> Result<u32, &'static str> {
    let (bytes, rest) = cursor.split_first_chunk().ok_or("truncated NCSI length")?;
    *cursor = rest;
    Ok(u32::from_le_bytes(*bytes))
}

/// Rebuild the entire trie from empty and bind the exact ordered row bytes.
/// Hashes in the header use Neo's internal UInt256 byte order.
pub fn prove_snapshot(input: &[u8]) -> Result<[u8; 152], &'static str> {
    if input.len() > MAX_INPUT {
        return Err("NCSI frame exceeds 8 MiB");
    }
    let (header, rows) = input
        .split_at_checked(HEADER_LEN)
        .ok_or("truncated NCSI header")?;
    if &header[..8] != b"NCSI\x01\0\0\0" {
        return Err("unsupported NCSI frame");
    }
    if header[44..48] == [0; 4] {
        return Err("NCSI requires a nonzero height");
    }
    let count = u64::from_le_bytes(header[112..].try_into().map_err(|_| "invalid NCSI count")?);
    if !(1..=MAX_ROWS).contains(&count) {
        return Err("NCSI row count out of range");
    }

    let mut root = MptNode::Empty;
    let mut store = WitnessNodeStore::default();
    let mut cursor = rows;
    let mut previous: &[u8] = &[];
    for _ in 0..count {
        let key_len = read_u32(&mut cursor)?;
        let value_len = read_u32(&mut cursor)?;
        if !(4..=MAX_KEY_BYTES).contains(&key_len) || value_len as usize > MAX_VALUE_LENGTH {
            return Err("invalid NCSI row length");
        }
        let key = take(&mut cursor, key_len as usize)?;
        let value = take(&mut cursor, value_len as usize)?;
        let id = i32::from_le_bytes(*key.first_chunk().ok_or("missing contract ID")?);
        if matches!(id, -4 | i32::MIN) {
            return Err("excluded NCSI contract ID");
        }
        if key <= previous {
            return Err("NCSI keys must be strictly increasing");
        }
        previous = key;
        // Convert the already bounded raw path high nibble first. The older
        // block guest's to_nibbles intentionally caps input at 68 bytes.
        let path: Vec<_> = key.iter().flat_map(|&b| [b >> 4, b & 15]).collect();
        put_node(&mut store, &mut root, &path, Vec::from(value), 0)
            .map_err(|_| "MPT insertion failed")?;
    }
    if !cursor.is_empty() {
        return Err("trailing NCSI data");
    }
    if root.hash().map_err(|_| "MPT hashing failed")?.to_array() != header[80..112] {
        return Err("NCSI state root mismatch");
    }
    let digest = Sha256::new()
        .chain_update(DOMAIN)
        .chain_update(rows)
        .chain_update(count.to_le_bytes())
        .finalize();
    let mut journal = [0; 152];
    journal[..HEADER_LEN].copy_from_slice(header);
    journal[..4].copy_from_slice(b"NCSJ");
    journal[HEADER_LEN..].copy_from_slice(&digest);
    Ok(journal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{boxed::Box, vec};
    use neo_zk_guest::mpt::to_nibbles;

    fn header(count: u64) -> Vec<u8> {
        let mut bytes = b"NCSI\x01\0\0\0".to_vec();
        bytes.extend(0x1234_5678u32.to_le_bytes());
        bytes.extend([0x45; 32]);
        bytes.extend(1u32.to_le_bytes());
        bytes.extend([0x67; 32]);
        bytes.extend([0; 32]);
        bytes.extend(count.to_le_bytes());
        bytes
    }

    fn row(bytes: &mut Vec<u8>, key: &[u8], value: &[u8]) {
        bytes.extend((key.len() as u32).to_le_bytes());
        bytes.extend((value.len() as u32).to_le_bytes());
        bytes.extend_from_slice(key);
        bytes.extend_from_slice(value);
    }

    fn single() -> Vec<u8> {
        let mut bytes = header(1);
        let root = MptNode::Extension {
            key: vec![0, 1, 0, 2, 0, 3, 0, 4],
            next: Box::new(MptNode::Leaf(Vec::new())),
        };
        bytes[80..112].copy_from_slice(&root.hash().unwrap().to_array());
        row(&mut bytes, &[1, 2, 3, 4], &[]);
        bytes
    }

    #[test]
    fn binds_row_encoding_and_count_with_empty_value() {
        let bytes = single();
        let out = prove_snapshot(&bytes).unwrap();
        assert_eq!(&out[..4], b"NCSJ");
        assert_eq!(&out[4..120], &bytes[4..120]);
        let expected = Sha256::digest(
            b"neo-rs:NCSP:contract-state:v1\0\x04\0\0\0\0\0\0\0\x01\x02\x03\x04\x01\0\0\0\0\0\0\0",
        );
        assert_eq!(&out[120..], &expected[..]);
    }

    #[test]
    fn rejects_unsupported_header_truncation_wrong_root_and_trailing_data() {
        let input = single();
        for end in 0..input.len() {
            assert!(prove_snapshot(&input[..end]).is_err());
        }
        for offset in [0, 4, 5, 6, 7, 44, 80, 111, 128] {
            let mut bad = input.clone();
            bad[offset] ^= 1;
            assert!(prove_snapshot(&bad).is_err(), "offset {offset}");
        }
        for count in [0, 2, 8193, (1u64 << 32) + 1, u64::MAX] {
            let mut bad = input.clone();
            bad[112..120].copy_from_slice(&count.to_le_bytes());
            assert!(prove_snapshot(&bad).is_err());
        }
        let mut bad = input;
        bad.push(0);
        assert_eq!(prove_snapshot(&bad), Err("trailing NCSI data"));
    }

    #[test]
    fn rejects_noncontract_rows_and_invalid_sizes_before_insertion() {
        for id in [-4, i32::MIN] {
            let mut input = header(1);
            let mut key = id.to_le_bytes().to_vec();
            key.push(7);
            row(&mut input, &key, &[]);
            assert_eq!(prove_snapshot(&input), Err("excluded NCSI contract ID"));
        }
        for (key_len, value_len) in [(3, 0), (82, 0), (4, 131_077)] {
            let mut input = header(1);
            row(&mut input, &vec![1; key_len], &vec![0; value_len]);
            assert_eq!(prove_snapshot(&input), Err("invalid NCSI row length"));
        }
    }

    #[test]
    fn rejects_duplicate_and_descending_keys_even_if_the_trie_would_accept_them() {
        for second in [[1, 2, 3, 4], [1, 2, 3, 3]] {
            let mut input = single();
            input[112..120].copy_from_slice(&2u64.to_le_bytes());
            row(&mut input, &second, &[]);
            assert_eq!(
                prove_snapshot(&input),
                Err("NCSI keys must be strictly increasing")
            );
        }
    }

    #[test]
    fn accepts_huyao_internal_paths_and_full_mpt_leaf_values() {
        for (prefix, overhead) in [(1, 9), (2, 17)] {
            for n in [51, 52, 64] {
                let mut key = vec![0x42; overhead + n];
                key[..4].copy_from_slice(&(-12i32).to_le_bytes());
                key[4] = prefix;
                let mut path = to_nibbles(&key[..4]).unwrap();
                // The shared block guest limits its raw keys to 68 bytes.
                for chunk in key[4..].chunks(64) {
                    path.extend(to_nibbles(chunk).unwrap());
                }
                let value = vec![0x5a; 131_076];
                let root = MptNode::Extension {
                    key: path,
                    next: Box::new(MptNode::Leaf(value.clone())),
                };
                let mut input = header(1);
                row(&mut input, &key, &value);
                input[80..112].copy_from_slice(&root.hash().unwrap().to_array());
                assert!(prove_snapshot(&input).is_ok());
            }
        }
    }

    #[test]
    fn accepts_exact_frame_count_and_byte_limits() {
        let mut input = header(8192);
        let mut store = WitnessNodeStore::default();
        let mut root = MptNode::Empty;
        let mut remaining = 8 * 1024 * 1024 - input.len() - 8192 * (8 + 68);
        let value = vec![0x5a; 65_535];
        for index in 0..8192u32 {
            let mut key = [0; 68];
            key[..4].copy_from_slice(&(-5i32).to_le_bytes());
            key[4..8].copy_from_slice(&index.to_be_bytes());
            let part = &value[..remaining.min(value.len())];
            remaining -= part.len();
            row(&mut input, &key, part);
            put_node(
                &mut store,
                &mut root,
                &to_nibbles(&key).unwrap(),
                part.to_vec(),
                0,
            )
            .unwrap();
        }
        input[80..112].copy_from_slice(&root.hash().unwrap().to_array());
        assert_eq!(input.len(), 8 * 1024 * 1024);
        assert!(prove_snapshot(&input).is_ok());
        input.push(0);
        assert_eq!(prove_snapshot(&input), Err("NCSI frame exceeds 8 MiB"));
    }
}
