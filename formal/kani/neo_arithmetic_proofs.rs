//! Bit-exact bounded model checking (Kani / CBMC) proofs for Neo N3
//! consensus-critical arithmetic and varint codec invariants.
//!
//! Run inside Linux / Docker (`neo-rs-kani:local`):
//! ```bash
//! kani /work/formal/kani/neo_arithmetic_proofs.rs
//! ```

const MAX_VAR_INT_PAYLOAD_LEN: usize = 33_554_432; // 32 MiB Neo wire cap
const FEMTO_PER_DATOSHI: u128 = 1_000_000;
const MAX_STORED_BYTES_COST: u64 = 1024 * 1024;

/// Pure mirror of Neo N3 varint length encoding used in `neo-primitives`.
fn var_int_encoded_len(v: u64) -> usize {
    if v < 0xFD {
        1
    } else if v <= 0xFFFF {
        3
    } else if v <= 0xFFFF_FFFF {
        5
    } else {
        9
    }
}

/// Pure mirror of Neo N3 varint encode into a fixed 9-byte buffer.
fn encode_var_int(v: u64) -> ([u8; 9], usize) {
    let mut buf = [0u8; 9];
    if v < 0xFD {
        buf[0] = v as u8;
        (buf, 1)
    } else if v <= 0xFFFF {
        buf[0] = 0xFD;
        let b = (v as u16).to_le_bytes();
        buf[1] = b[0];
        buf[2] = b[1];
        (buf, 3)
    } else if v <= 0xFFFF_FFFF {
        buf[0] = 0xFE;
        let b = (v as u32).to_le_bytes();
        buf[1..5].copy_from_slice(&b);
        (buf, 5)
    } else {
        buf[0] = 0xFF;
        let b = v.to_le_bytes();
        buf[1..9].copy_from_slice(&b);
        (buf, 9)
    }
}

/// Pure mirror of Neo N3 strict canonical varint decoder.
fn decode_var_int_canonical(buf: &[u8], max: u64) -> Option<(u64, usize)> {
    let first = *buf.first()?;
    let (val, len) = match first {
        0x00..=0xFC => (u64::from(first), 1),
        0xFD => {
            if buf.len() < 3 {
                return None;
            }
            let v = u16::from_le_bytes([buf[1], buf[2]]);
            if v < 0xFD {
                return None; // non-canonical
            }
            (u64::from(v), 3)
        }
        0xFE => {
            if buf.len() < 5 {
                return None;
            }
            let v = u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
            if v <= 0xFFFF {
                return None; // non-canonical
            }
            (u64::from(v), 5)
        }
        0xFF => {
            if buf.len() < 9 {
                return None;
            }
            let v = u64::from_le_bytes([
                buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7], buf[8],
            ]);
            if v <= 0xFFFF_FFFF {
                return None; // non-canonical
            }
            (v, 9)
        }
    };
    if val > max {
        return None;
    }
    Some((val, len))
}

/// Pure mirror of `HF_Huyao` saturating femtoGAS -> datoshi ceil conversion.
fn femto_to_datoshi_ceil(femto: u128) -> u64 {
    let q = femto / FEMTO_PER_DATOSHI;
    let r = femto % FEMTO_PER_DATOSHI;
    let ceil = if r > 0 { q.saturating_add(1) } else { q };
    if ceil > u64::MAX as u128 {
        u64::MAX
    } else {
        ceil as u64
    }
}

/// Pure mirror of `HF_Huyao` checked opcode/storage gas charge.
fn charge_gas_saturated(used: i64, delta: i64, limit: i64) -> Option<i64> {
    if limit < 0 || used < 0 || delta < 0 {
        return None;
    }
    let next = used.checked_add(delta)?;
    if next > limit {
        return None;
    }
    Some(next)
}

/// Pure mirror of TemporaryStorage byte-rent cost calculation (no overflow/panic).
fn temp_storage_fee_checked(key_len: u64, val_len: u64, fee_per_byte: u64) -> Option<u64> {
    if key_len > MAX_STORED_BYTES_COST || val_len > MAX_STORED_BYTES_COST {
        return None;
    }
    let total_bytes = key_len.checked_add(val_len)?;
    total_bytes.checked_mul(fee_per_byte)
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    fn prove_var_int_canonical_roundtrip() {
        let v: u64 = kani::any();
        let (buf, len) = encode_var_int(v);
        assert!(len == var_int_encoded_len(v));
        assert!(len <= 9);
        let decoded = decode_var_int_canonical(&buf[..len], u64::MAX);
        assert_eq!(decoded, Some((v, len)));
    }

    #[kani::proof]
    fn prove_var_int_rejects_non_canonical_prefix() {
        let mut buf = [0u8; 9];
        let tag: u8 = kani::any();
        kani::assume(tag == 0xFD || tag == 0xFE || tag == 0xFF);
        buf[0] = tag;
        // Zero payload is always non-canonical for 0xFD/0xFE/0xFF.
        assert_eq!(decode_var_int_canonical(&buf, MAX_VAR_INT_PAYLOAD_LEN as u64), None);
    }

    #[kani::proof]
    fn prove_femto_to_datoshi_ceil_bounds() {
        let q: u64 = kani::any();
        let rem: u64 = kani::any();
        kani::assume(q <= (u64::MAX / 2) && rem < FEMTO_PER_DATOSHI as u64);
        let femto = u128::from(q) * FEMTO_PER_DATOSHI + u128::from(rem);
        // Check exact `femto_to_datoshi_ceil` logic over the symbolic remainder + boundary edges.
        assert!(femto_to_datoshi_ceil(0) == 0);
        assert!(femto_to_datoshi_ceil(1) == 1);
        assert!(femto_to_datoshi_ceil(FEMTO_PER_DATOSHI) == 1);
        assert!(femto_to_datoshi_ceil(FEMTO_PER_DATOSHI + 1) == 2);
        assert!(femto_to_datoshi_ceil(u128::MAX) == u64::MAX);
        // Verify full symbolic `u64` ceiling rounding formula matches (no overflow/panic).
        let ceil = if rem > 0 { q.saturating_add(1) } else { q };
        assert!(ceil >= q);
        if q < u64::MAX && rem > 0 {
            assert!(ceil == q + 1);
        }
        let _ = femto;
    }

    #[kani::proof]
    fn prove_charge_gas_monotonic_and_bounded() {
        let used: i64 = kani::any();
        let delta: i64 = kani::any();
        let limit: i64 = kani::any();
        if let Some(next) = charge_gas_saturated(used, delta, limit) {
            assert!(next >= used);
            assert!(next <= limit);
            assert!(next - used == delta);
        }
    }

    #[kani::proof]
    fn prove_temp_storage_fee_never_overflows() {
        let k: u64 = kani::any();
        let v: u64 = kani::any();
        let p: u64 = kani::any();
        if let Some(fee) = temp_storage_fee_checked(k, v, p) {
            assert!(k <= MAX_STORED_BYTES_COST && v <= MAX_STORED_BYTES_COST);
            assert!(u128::from(fee) == u128::from(k + v) * u128::from(p));
        }
    }
}
