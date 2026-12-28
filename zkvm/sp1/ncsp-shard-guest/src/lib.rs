//! Rebuild a single NCSF v1 subtree and bind its ordered full rows in NCSW.
//! The host must match the row digest to the intended prefix, check coverage
//! and combine all subroots against an independently anchored state root.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;
use neo_zk_guest::mpt::{MAX_VALUE_LENGTH, MptNode, WitnessNodeStore, put_node};
use sha2::{Digest, Sha256};

const HEADER_LEN: usize = 124;
const MAX_INPUT: usize = 8 * 1024 * 1024;
const MAX_ROWS: u64 = 8192;
// Includes the native TemporaryStorage expiry index around a 64-byte key.
const MAX_KEY_BYTES: usize = 4 + 1 + 8 + 4 + 64;
const DOMAIN: &[u8] = b"neo-rs:NCSP:contract-shard:v1\0";

fn take<'a>(cursor: &mut &'a [u8], len: usize) -> Result<&'a [u8], &'static str> {
    let (bytes, rest) = cursor.split_at_checked(len).ok_or("truncated NCSF frame")?;
    *cursor = rest;
    Ok(bytes)
}

fn read_length(cursor: &mut &[u8]) -> Result<usize, &'static str> {
    let (bytes, rest) = cursor.split_first_chunk().ok_or("truncated NCSF length")?;
    *cursor = rest;
    Ok(u32::from_le_bytes(*bytes) as usize)
}

/// Bind the common depth, full raw keys and values, and the local MPT root.
/// The network, genesis, height, tip and global root are supplied context.
pub fn prove_shard(input: &[u8]) -> Result<[u8; 188], &'static str> {
    if input.len() > MAX_INPUT {
        return Err("NCSF frame exceeds 8 MiB");
    }
    let (header, rows) = input
        .split_at_checked(HEADER_LEN)
        .ok_or("truncated NCSF header")?;
    if &header[..8] != b"NCSF\x01\0\0\0" {
        return Err("unsupported NCSF frame");
    }
    if header[44..48] == [0; 4] {
        return Err("NCSF requires a nonzero height");
    }
    let count = u64::from_le_bytes(
        header[112..120]
            .try_into()
            .map_err(|_| "invalid NCSF count")?,
    );
    if !(1..=MAX_ROWS).contains(&count) {
        return Err("NCSF row count out of range");
    }
    let depth =
        u32::from_le_bytes(header[120..].try_into().map_err(|_| "invalid NCSF depth")?) as usize;
    if depth > MAX_KEY_BYTES * 2 {
        return Err("NCSF depth out of range");
    }

    let mut root = MptNode::Empty;
    let mut store = WitnessNodeStore::default();
    let mut cursor = rows;
    let mut previous: &[u8] = &[];
    let mut prefix = Vec::with_capacity(depth);
    let mut path = Vec::with_capacity(MAX_KEY_BYTES * 2);
    for index in 0..count {
        let key_len = read_length(&mut cursor)?;
        let value_len = read_length(&mut cursor)?;
        if !(4..=MAX_KEY_BYTES).contains(&key_len) || value_len > MAX_VALUE_LENGTH {
            return Err("invalid NCSF row length");
        }
        let key = take(&mut cursor, key_len)?;
        let value = take(&mut cursor, value_len)?;
        let id = i32::from_le_bytes(*key.first_chunk().ok_or("missing contract ID")?);
        if matches!(id, -4 | i32::MIN) {
            return Err("excluded NCSF contract ID");
        }
        if key <= previous {
            return Err("NCSF keys must be strictly increasing");
        }
        previous = key;
        // The block guest's to_nibbles caps raw keys at 68 bytes. Expand the
        // full bounded path before splitting so odd nibble depths stay exact.
        path.clear();
        path.extend(key.iter().flat_map(|&b| [b >> 4, b & 15]));
        let (head, suffix) = path
            .split_at_checked(depth)
            .ok_or("NCSF key shorter than depth")?;
        if index == 0 {
            prefix.extend_from_slice(head);
        } else if head != prefix.as_slice() {
            return Err("inconsistent NCSF prefix");
        }
        put_node(&mut store, &mut root, suffix, Vec::from(value), 0)
            .map_err(|_| "MPT insertion failed")?;
    }
    if !cursor.is_empty() {
        return Err("trailing NCSF data");
    }
    let subroot = root.hash().map_err(|_| "MPT hashing failed")?;
    let digest = Sha256::new()
        .chain_update(DOMAIN)
        .chain_update(rows)
        .chain_update(count.to_le_bytes())
        .finalize();
    let mut journal = [0; 188];
    journal[..HEADER_LEN].copy_from_slice(header);
    journal[..4].copy_from_slice(b"NCSW");
    journal[124..156].copy_from_slice(&digest);
    journal[156..].copy_from_slice(&subroot.to_array());
    Ok(journal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{boxed::Box, vec};

    fn header(count: u64, depth: u32) -> Vec<u8> {
        let mut bytes = b"NCSF\x01\0\0\0".to_vec();
        bytes.extend(0x1234_5678u32.to_le_bytes());
        bytes.extend([0x45; 32]);
        bytes.extend(1u32.to_le_bytes());
        bytes.extend([0x67; 32]);
        bytes.extend([0x89; 32]);
        bytes.extend(count.to_le_bytes());
        bytes.extend(depth.to_le_bytes());
        bytes
    }

    fn row(bytes: &mut Vec<u8>, key: &[u8], value: &[u8]) {
        bytes.extend((key.len() as u32).to_le_bytes());
        bytes.extend((value.len() as u32).to_le_bytes());
        bytes.extend_from_slice(key);
        bytes.extend_from_slice(value);
    }

    fn single(depth: u32) -> Vec<u8> {
        let mut input = header(1, depth);
        row(&mut input, &[1, 2, 3, 4], &[]);
        input
    }

    fn check_root(input: &[u8], expected: MptNode) {
        let out = prove_shard(input).unwrap();
        assert_eq!(&out[..4], b"NCSW");
        assert_eq!(&out[4..124], &input[4..124]);
        assert_eq!(&out[156..], &expected.hash().unwrap().to_array());
    }

    #[test]
    fn binds_full_rows_and_count_even_when_the_entire_path_is_consumed() {
        let input = single(8);
        check_root(&input, MptNode::Leaf(Vec::new()));
        let expected = Sha256::digest(
            b"neo-rs:NCSP:contract-shard:v1\0\x04\0\0\0\0\0\0\0\x01\x02\x03\x04\x01\0\0\0\0\0\0\0",
        );
        let full = prove_shard(&single(0)).unwrap();
        let leaf = prove_shard(&input).unwrap();
        assert_eq!(&leaf[124..156], &expected[..]);
        assert_eq!(&full[124..156], &leaf[124..156]);
        assert_ne!(&full[156..], &leaf[156..]);
        check_root(
            &single(0),
            MptNode::Extension {
                key: vec![0, 1, 0, 2, 0, 3, 0, 4],
                next: Box::new(MptNode::Leaf(Vec::new())),
            },
        );
    }

    #[test]
    fn odd_prefix_keeps_the_low_nibble_and_rejects_other_shards() {
        let mut input = header(2, 7);
        row(&mut input, &[1, 2, 3, 0xa1], &[4]);
        row(&mut input, &[1, 2, 3, 0xaf], &[5]);
        let mut branch = MptNode::empty_branch();
        if let MptNode::Branch(children) = &mut branch {
            children[1] = MptNode::Leaf(vec![4]);
            children[15] = MptNode::Leaf(vec![5]);
        }
        check_root(&input, branch);
        let last = input.len() - 2;
        input[last] = 0xbf;
        assert_eq!(prove_shard(&input), Err("inconsistent NCSF prefix"));
    }

    #[test]
    fn prefix_key_precedes_descendants_and_uses_slot_sixteen() {
        let mut input = header(2, 8);
        row(&mut input, &[1, 2, 3, 4], &[]);
        row(&mut input, &[1, 2, 3, 4, 0x0a], &[6]);
        let mut branch = MptNode::empty_branch();
        if let MptNode::Branch(children) = &mut branch {
            children[16] = MptNode::Leaf(Vec::new());
            children[0] = MptNode::Extension {
                key: vec![10],
                next: Box::new(MptNode::Leaf(vec![6])),
            };
        }
        check_root(&input, branch);
    }

    #[test]
    fn recombines_a_value_shard_and_odd_depth_children_to_the_unsplit_root() {
        fn reference(frame: &[u8]) -> MptNode {
            let out = prove_shard(frame).unwrap();
            let bytes: [u8; 32] = out[156..].try_into().unwrap();
            MptNode::Hash(bytes.into())
        }

        let value = single(8);
        let mut left = header(2, 9);
        row(&mut left, &[1, 2, 3, 4, 0xa1], &[1]);
        row(&mut left, &[1, 2, 3, 4, 0xaf], &[2]);
        let mut right = header(1, 9);
        row(&mut right, &[1, 2, 3, 4, 0xf0], &[3]);
        let mut branch = MptNode::empty_branch();
        if let MptNode::Branch(children) = &mut branch {
            children[16] = reference(&value);
            children[10] = reference(&left);
            children[15] = reference(&right);
        }
        let mut whole = header(4, 0);
        for shard in [&value, &left, &right] {
            whole.extend_from_slice(&shard[124..]);
        }
        check_root(
            &whole,
            MptNode::Extension {
                key: vec![0, 1, 0, 2, 0, 3, 0, 4],
                next: Box::new(branch),
            },
        );
    }

    #[test]
    fn accepts_long_internal_keys_and_maximum_depth_and_value() {
        for len in 69..=81 {
            let mut key = vec![0xab; len];
            key[..4].copy_from_slice(&(-12i32).to_le_bytes());
            key[4] = 2;
            let value = vec![0x5a; if len == 81 { 131_076 } else { 1 }];
            let mut input = header(1, (len * 2 - 1) as u32);
            row(&mut input, &key, &value);
            check_root(
                &input,
                MptNode::Extension {
                    key: vec![11],
                    next: Box::new(MptNode::Leaf(value.clone())),
                },
            );
            input[120..124].copy_from_slice(&((len * 2) as u32).to_le_bytes());
            check_root(&input, MptNode::Leaf(value));
        }
    }

    #[test]
    fn rejects_noncontract_keys_wrong_order_duplicates_and_invalid_lengths() {
        for id in [-4, i32::MIN] {
            let mut input = header(1, 8);
            row(&mut input, &id.to_le_bytes(), &[]);
            assert_eq!(prove_shard(&input), Err("excluded NCSF contract ID"));
        }
        for second in [[1, 2, 3, 4], [1, 2, 3, 3]] {
            let mut input = header(2, 7);
            row(&mut input, &[1, 2, 3, 4], &[1]);
            row(&mut input, &second, &[2]);
            assert_eq!(
                prove_shard(&input),
                Err("NCSF keys must be strictly increasing")
            );
        }
        for (key_len, value_len) in [(3, 0), (82, 0), (4, 131_077)] {
            let mut input = header(1, 0);
            row(&mut input, &vec![1; key_len], &vec![0; value_len]);
            assert_eq!(prove_shard(&input), Err("invalid NCSF row length"));
        }
    }

    #[test]
    fn rejects_bad_header_depth_count_truncation_and_extra_bytes() {
        let mut input = header(1, 3);
        row(&mut input, &[1, 2, 3, 4], &[5, 6]);
        for end in 0..input.len() {
            assert!(prove_shard(&input[..end]).is_err(), "end {end}");
        }
        for offset in [0, 4, 5, 6, 7, 44] {
            let mut bad = input.clone();
            bad[offset] ^= 1;
            assert!(prove_shard(&bad).is_err(), "offset {offset}");
        }
        for count in [0, 2, 8193, (1u64 << 32) + 1, u64::MAX] {
            let mut bad = input.clone();
            bad[112..120].copy_from_slice(&count.to_le_bytes());
            assert!(prove_shard(&bad).is_err());
        }
        assert_eq!(prove_shard(&single(9)), Err("NCSF key shorter than depth"));
        for depth in [163, u32::MAX] {
            assert_eq!(prove_shard(&single(depth)), Err("NCSF depth out of range"));
        }
        input.push(0);
        assert_eq!(prove_shard(&input), Err("trailing NCSF data"));
    }

    #[test]
    fn accepts_exact_row_and_byte_limits_but_rejects_one_byte_more() {
        let mut input = header(8192, 8);
        let value = vec![0x5a; 131_076];
        let mut remaining = 8 * 1024 * 1024 - input.len() - 8192 * (8 + 6);
        for i in 0..8192u16 {
            let mut key = [1, 2, 3, 4, 0, 0];
            key[4..].copy_from_slice(&i.to_be_bytes());
            let part = &value[..remaining.min(value.len())];
            remaining -= part.len();
            row(&mut input, &key, part);
        }
        assert_eq!(input.len(), 8 * 1024 * 1024);
        assert!(prove_shard(&input).is_ok());
        input.push(0);
        assert_eq!(prove_shard(&input), Err("NCSF frame exceeds 8 MiB"));
    }
}
