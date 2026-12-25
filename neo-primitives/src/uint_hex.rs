#[cfg(not(feature = "std"))]
use crate::alloc_prelude::*;
use crate::error::{PrimitiveError, PrimitiveResult};

pub(crate) fn parse_reversed_hex<const N: usize>(s: &str) -> PrimitiveResult<[u8; N]> {
    let s = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);

    if s.len() != N * 2 {
        return Err(invalid_format());
    }

    let mut bytes = [0u8; N];
    crate::hex::decode_to_slice(s, &mut bytes).map_err(|_| invalid_format())?;
    bytes.reverse();
    Ok(bytes)
}

const HEX_PAIRS_LOWER: [[u8; 2]; 256] = {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut table = [[0u8; 2]; 256];
    let mut i = 0usize;
    while i < 256 {
        table[i] = [DIGITS[i >> 4], DIGITS[i & 0x0f]];
        i += 1;
    }
    table
};

#[inline]
fn write_reversed_hex_slice<const N: usize>(bytes: [u8; N], out: &mut [u8]) {
    debug_assert_eq!(out.len(), 2 + N * 2);
    out[0] = b'0';
    out[1] = b'x';
    let mut idx = 2;
    let mut i = N;
    while i > 0 {
        i -= 1;
        let pair = HEX_PAIRS_LOWER[bytes[i] as usize];
        out[idx] = pair[0];
        out[idx + 1] = pair[1];
        idx += 2;
    }
}

#[inline]
pub(crate) fn format_reversed_hex_to_fmt<const N: usize>(
    bytes: [u8; N],
    f: &mut core::fmt::Formatter<'_>,
) -> core::fmt::Result {
    if N <= 32 {
        let mut buf = [0u8; 66];
        let len = 2 + N * 2;
        write_reversed_hex_slice(bytes, &mut buf[..len]);
        // SAFETY-FREE: every byte in `buf[..len]` is ASCII ('0', 'x', or lowercase hex).
        let text = core::str::from_utf8(&buf[..len]).expect("ASCII hex buffer is valid UTF-8");
        f.write_str(text)
    } else {
        f.write_str(&format_reversed_hex(bytes))
    }
}

#[inline]
pub(crate) fn format_reversed_hex<const N: usize>(bytes: [u8; N]) -> String {
    let mut buf = vec![0u8; 2 + N * 2];
    write_reversed_hex_slice(bytes, &mut buf);
    String::from_utf8(buf).expect("ASCII hex buffer is valid UTF-8")
}

fn invalid_format() -> PrimitiveError {
    PrimitiveError::InvalidFormat {
        message: "Invalid format".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reversed_hex_accepts_optional_prefixes() {
        let expected = [1, 0];

        assert_eq!(parse_reversed_hex::<2>("0001").unwrap(), expected);
        assert_eq!(parse_reversed_hex::<2>("0x0001").unwrap(), expected);
        assert_eq!(parse_reversed_hex::<2>("0X0001").unwrap(), expected);
    }

    #[test]
    fn parse_reversed_hex_rejects_invalid_length_or_digits() {
        assert!(parse_reversed_hex::<2>("001").is_err());
        assert!(parse_reversed_hex::<2>("00001").is_err());
        assert!(parse_reversed_hex::<2>("00zz").is_err());
    }

    #[test]
    fn format_reversed_hex_uses_0x_prefix_and_reversed_bytes() {
        assert_eq!(format_reversed_hex([1, 2, 3]), "0x030201");
    }
}
