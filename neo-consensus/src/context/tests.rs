#![allow(dead_code, unused_imports)]
use super::*;
use crate::test_support::create_test_validators;

fn message_hash(index: u32) -> UInt256 {
    let mut hash_bytes = [0u8; 32];
    hash_bytes[0..4].copy_from_slice(&index.to_le_bytes());
    UInt256::from_bytes(&hash_bytes).unwrap()
}

mod part_1;
mod part_2;
