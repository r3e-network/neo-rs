#![allow(unsafe_code)]
//! Neo compact integer helpers.
//!
//! These helpers implement the Bitcoin-style compact integer encoding used by
//! Neo wire formats and binary serialization. They are intentionally not SCALE,
//! RLP, or any other external protocol codec.

#[cfg(not(feature = "std"))]
use crate::alloc_prelude::*;

/// Marker byte indicating the following 2 bytes encode a u16 in little-endian format.
pub const VAR_INT_U16_MARKER: u8 = 0xFD;

/// Marker byte indicating the following 4 bytes encode a u32 in little-endian format.
pub const VAR_INT_U32_MARKER: u8 = 0xFE;

/// Marker byte indicating the following 8 bytes encode a u64 in little-endian format.
pub const VAR_INT_U64_MARKER: u8 = 0xFF;

/// Attempts to read a compact integer from the beginning of `src`.
///
/// Returns `None` when the slice does not yet contain enough bytes. This is
/// useful for streaming decoders that must leave partial frames buffered.
#[inline]
#[must_use]
pub fn read_var_int_prefix(src: &[u8]) -> Option<(u64, usize)> {
    let prefix = *src.first()?;

    match prefix {
        VAR_INT_U16_MARKER => {
            if src.len() < 3 {
                return None;
            }
            // SAFETY: `src.len() >= 3`, so reading an unaligned `u16` at offset 1 is in-bounds.
            let raw = unsafe { core::ptr::read_unaligned(src.as_ptr().add(1).cast::<u16>()) };
            Some((u64::from(u16::from_le(raw)), 3))
        }
        VAR_INT_U32_MARKER => {
            if src.len() < 5 {
                return None;
            }
            // SAFETY: `src.len() >= 5`, so reading an unaligned `u32` at offset 1 is in-bounds.
            let raw = unsafe { core::ptr::read_unaligned(src.as_ptr().add(1).cast::<u32>()) };
            Some((u64::from(u32::from_le(raw)), 5))
        }
        VAR_INT_U64_MARKER => {
            if src.len() < 9 {
                return None;
            }
            // SAFETY: `src.len() >= 9`, so reading an unaligned `u64` at offset 1 is in-bounds.
            let raw = unsafe { core::ptr::read_unaligned(src.as_ptr().add(1).cast::<u64>()) };
            Some((u64::from_le(raw), 9))
        }
        value => Some((u64::from(value), 1)),
    }
}

/// Appends `value` using Neo compact integer encoding.
#[inline]
pub fn write_var_int(value: u64, dst: &mut Vec<u8>) {
    if value < VAR_INT_U16_MARKER as u64 {
        dst.push(value as u8);
    } else if value <= 0xFFFF {
        dst.reserve(3);
        let len = dst.len();
        // SAFETY: `dst.reserve(3)` guarantees at least 3 writable spare bytes at `len`.
        unsafe {
            let p = dst.as_mut_ptr().add(len);
            p.write(VAR_INT_U16_MARKER);
            core::ptr::write_unaligned(p.add(1).cast::<u16>(), (value as u16).to_le());
            dst.set_len(len + 3);
        }
    } else if value <= 0xFFFF_FFFF {
        dst.reserve(5);
        let len = dst.len();
        // SAFETY: `dst.reserve(5)` guarantees at least 5 writable spare bytes at `len`.
        unsafe {
            let p = dst.as_mut_ptr().add(len);
            p.write(VAR_INT_U32_MARKER);
            core::ptr::write_unaligned(p.add(1).cast::<u32>(), (value as u32).to_le());
            dst.set_len(len + 5);
        }
    } else {
        dst.reserve(9);
        let len = dst.len();
        // SAFETY: `dst.reserve(9)` guarantees at least 9 writable spare bytes at `len`.
        unsafe {
            let p = dst.as_mut_ptr().add(len);
            p.write(VAR_INT_U64_MARKER);
            core::ptr::write_unaligned(p.add(1).cast::<u64>(), value.to_le());
            dst.set_len(len + 9);
        }
    }
}

/// Returns the number of bytes required to encode `value`.
#[inline]
#[must_use]
pub const fn encoded_len(value: u64) -> usize {
    if value < VAR_INT_U16_MARKER as u64 {
        1
    } else if value <= 0xFFFF {
        3
    } else if value <= 0xFFFF_FFFF {
        5
    } else {
        9
    }
}

/// Appends a Neo var-bytes payload to `dst`.
///
/// # Zero-Copy Optimization
///
/// The input `bytes` slice is written directly without intermediate copies.
/// The function pre-reserves capacity to avoid reallocation when the total
/// size (prefix + payload) is known upfront.
#[inline]
pub fn write_var_bytes(bytes: &[u8], dst: &mut Vec<u8>) {
    let payload_len = bytes.len();
    let prefix_len = encoded_len(payload_len as u64);
    let total = prefix_len + payload_len;
    dst.reserve(total);
    let len = dst.len();
    // SAFETY: `dst.reserve(total)` guarantees `total` writable spare bytes starting at `len`,
    // and `bytes` is a separate live slice that does not alias `dst`'s spare capacity.
    unsafe {
        let mut p = dst.as_mut_ptr().add(len);
        let v = payload_len as u64;
        if v < VAR_INT_U16_MARKER as u64 {
            p.write(v as u8);
            p = p.add(1);
        } else if v <= 0xFFFF {
            p.write(VAR_INT_U16_MARKER);
            core::ptr::write_unaligned(p.add(1).cast::<u16>(), (v as u16).to_le());
            p = p.add(3);
        } else if v <= 0xFFFF_FFFF {
            p.write(VAR_INT_U32_MARKER);
            core::ptr::write_unaligned(p.add(1).cast::<u32>(), (v as u32).to_le());
            p = p.add(5);
        } else {
            p.write(VAR_INT_U64_MARKER);
            core::ptr::write_unaligned(p.add(1).cast::<u64>(), v.to_le());
            p = p.add(9);
        }
        if payload_len > 0 {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), p, payload_len);
        }
        dst.set_len(len + total);
    }
}

#[cfg(test)]
mod tests {
    use super::{encoded_len, read_var_int_prefix, write_var_bytes, write_var_int};

    #[test]
    fn reads_var_int_prefix_without_consuming() {
        let cases: &[(&[u8], u64, usize)] = &[
            (&[0xFC], 0xFC, 1),
            (&[0xFD, 0xFD, 0x00], 0xFD, 3),
            (&[0xFD, 0xFF, 0xFF], 0xFFFF, 3),
            (&[0xFE, 0x00, 0x00, 0x01, 0x00], 0x1_0000, 5),
            (&[0xFE, 0xFF, 0xFF, 0xFF, 0xFF], 0xFFFF_FFFF, 5),
            (&[0xFF, 0, 0, 0, 0, 1, 0, 0, 0], 0x1_0000_0000, 9),
        ];

        for (encoded, value, width) in cases {
            assert_eq!(read_var_int_prefix(encoded), Some((*value, *width)));
        }
    }

    #[test]
    fn waits_for_incomplete_var_int_prefix() {
        for encoded in [
            &[][..],
            &[0xFD][..],
            &[0xFD, 0x01][..],
            &[0xFE, 0, 0, 0][..],
            &[0xFF, 0, 0, 0, 0, 0, 0, 0][..],
        ] {
            assert_eq!(read_var_int_prefix(encoded), None);
        }
    }

    #[test]
    fn reads_non_canonical_prefix_for_legacy_compatibility() {
        let cases: &[(&[u8], u64, usize)] = &[
            (&[0xFD, 0x01, 0x00], 1, 3),
            (&[0xFE, 0x01, 0x00, 0x00, 0x00], 1, 5),
            (
                &[0xFF, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
                1,
                9,
            ),
        ];

        for (encoded, value, width) in cases {
            assert_eq!(read_var_int_prefix(encoded), Some((*value, *width)));
        }
    }

    #[test]
    fn writes_canonical_var_int_encoding() {
        let cases: &[(u64, &[u8])] = &[
            (0xFC, &[0xFC]),
            (0xFD, &[0xFD, 0xFD, 0x00]),
            (0xFFFF, &[0xFD, 0xFF, 0xFF]),
            (0x1_0000, &[0xFE, 0x00, 0x00, 0x01, 0x00]),
            (0xFFFF_FFFF, &[0xFE, 0xFF, 0xFF, 0xFF, 0xFF]),
            (0x1_0000_0000, &[0xFF, 0, 0, 0, 0, 1, 0, 0, 0]),
        ];

        for (value, expected) in cases {
            let mut encoded = Vec::new();
            write_var_int(*value, &mut encoded);
            assert_eq!(&encoded, expected);
        }
    }

    #[test]
    fn calculates_encoded_var_int_length() {
        let cases = [
            (0, 1),
            (0xFC, 1),
            (0xFD, 3),
            (0xFFFF, 3),
            (0x1_0000, 5),
            (0xFFFF_FFFF, 5),
            (0x1_0000_0000, 9),
        ];

        for (value, expected) in cases {
            assert_eq!(encoded_len(value), expected);
        }
    }

    #[test]
    fn writes_var_bytes_without_intermediate_writer() {
        let mut encoded = Vec::new();

        write_var_bytes(&[0xAA, 0xBB], &mut encoded);

        assert_eq!(encoded, vec![0x02, 0xAA, 0xBB]);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_var_int_roundtrip_and_encoded_len() {
        let v: u64 = kani::any();
        let mut buf = Vec::with_capacity(9);
        write_var_int(v, &mut buf);
        let expected_len = encoded_len(v);
        assert_eq!(buf.len(), expected_len);
        assert!(expected_len == 1 || expected_len == 3 || expected_len == 5 || expected_len == 9);
        assert_eq!(read_var_int_prefix(&buf), Some((v, expected_len)));
    }

    #[kani::proof]
    fn prove_var_int_truncated_returns_none() {
        let v: u64 = kani::any();
        let mut buf = Vec::with_capacity(9);
        write_var_int(v, &mut buf);
        let cut: usize = kani::any();
        kani::assume(cut < buf.len());
        assert_eq!(read_var_int_prefix(&buf[..cut]), None);
    }

    #[kani::proof]
    fn prove_var_int_decoder_never_panics() {
        let raw: [u8; 9] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        if let Some((_, width)) = read_var_int_prefix(&raw[..len]) {
            assert!(width >= 1 && width <= len);
        }
    }

    #[kani::proof]
    fn prove_var_int_canonical_prefix_bounds() {
        let v: u64 = kani::any();
        let mut buf = Vec::with_capacity(9);
        write_var_int(v, &mut buf);
        if v < u64::from(VAR_INT_U16_MARKER) {
            assert_eq!(buf.len(), 1);
            assert_eq!(buf[0], v as u8);
        } else if v <= 0xFFFF {
            assert_eq!(buf.len(), 3);
            assert_eq!(buf[0], VAR_INT_U16_MARKER);
        } else if v <= 0xFFFF_FFFF {
            assert_eq!(buf.len(), 5);
            assert_eq!(buf[0], VAR_INT_U32_MARKER);
        } else {
            assert_eq!(buf.len(), 9);
            assert_eq!(buf[0], VAR_INT_U64_MARKER);
        }
    }
}
