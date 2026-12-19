//! NeoFS object range parsing (`Offset|Length`).
//!
//! Ports neo-go `pkg/services/helpers/neofs.parseRange`: the wire form is
//! `"<offset>|<length>"` with both halves validated by `strconv.ParseUint`
//! (base 10, 64-bit, digits only — a sign prefix is not permitted, which
//! Rust's `u64::from_str` alone does not enforce).

use crate::state_service::oracle::neofs_client::error::NeoFsError;

/// Parses a `"<offset>|<length>"` range string.
///
/// Errors mirror neo-go: a missing separator is
/// [`NeoFsError::InvalidRange`], and a rejected half wraps
/// `ErrInvalidRange` with the `invalid offset` / `invalid length` detail.
pub fn parse_range(s: &str) -> Result<(u64, u64), NeoFsError> {
    let Some((offset_part, length_part)) = s.split_once('|') else {
        return Err(NeoFsError::InvalidRange);
    };
    let offset = parse_uint_go(offset_part).ok_or(NeoFsError::InvalidRangeOffset)?;
    let length = parse_uint_go(length_part).ok_or(NeoFsError::InvalidRangeLength)?;
    Ok((offset, length))
}

/// `strconv.ParseUint(s, 10, 64)` semantics: digits only, no sign prefix,
/// no underscores (Rust's `u64::from_str` alone accepts a leading `+`).
fn parse_uint_go(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_ranges() {
        assert_eq!(parse_range("13|87"), Ok((13, 87)));
        assert_eq!(parse_range("0|0"), Ok((0, 0)));
        assert_eq!(parse_range("007|08"), Ok((7, 8)));
        assert_eq!(parse_range("18446744073709551615|1"), Ok((u64::MAX, 1)));
    }

    #[test]
    fn rejects_malformed_ranges() {
        assert!(matches!(
            parse_range("|87"),
            Err(NeoFsError::InvalidRangeOffset)
        ));
        assert!(matches!(
            parse_range("13|"),
            Err(NeoFsError::InvalidRangeLength)
        ));
        assert!(matches!(parse_range("1387"), Err(NeoFsError::InvalidRange)));
        assert!(matches!(
            parse_range("ab|87"),
            Err(NeoFsError::InvalidRangeOffset)
        ));
        // Signs are not permitted for unsigned parsing, and neither side
        // accepts underscores or whitespace.
        assert!(matches!(
            parse_range("+1|2"),
            Err(NeoFsError::InvalidRangeOffset)
        ));
        assert!(matches!(
            parse_range("-1|2"),
            Err(NeoFsError::InvalidRangeOffset)
        ));
        assert!(matches!(
            parse_range("1_0|2"),
            Err(NeoFsError::InvalidRangeOffset)
        ));
        assert!(matches!(
            parse_range("1 |2"),
            Err(NeoFsError::InvalidRangeOffset)
        ));
        // Only the first '|' separates; the rest belongs to the length.
        assert!(matches!(
            parse_range("1|2|3"),
            Err(NeoFsError::InvalidRangeLength)
        ));
        // u64 overflow rejects on the offending side.
        assert!(matches!(
            parse_range("18446744073709551616|1"),
            Err(NeoFsError::InvalidRangeOffset)
        ));
    }
}
