//! DER decoding of hardware signer responses.

use crate::error::{HsmError, HsmResult};

/// Size in bytes of each half of a secp256r1 `r || s` signature.
const COMPONENT_SIZE: usize = 32;

/// Converts an ASN.1 DER ECDSA signature to the 64-byte `r || s` form Neo uses.
///
/// Ledger and PKCS#11 devices both return DER. All indices are bounds-checked: a
/// malformed (or hostile) device response must produce an error, never a panic.
///
/// # Errors
///
/// Returns [`HsmError::SigningFailed`] when the signature is not DER.
pub fn signature_to_raw(der: &[u8]) -> HsmResult<Vec<u8>> {
    let invalid = |message: &str| HsmError::SigningFailed(message.to_string());

    // SEQUENCE with a short-form length that covers exactly the rest of the
    // input; an ECDSA signature is always far shorter than 128 bytes.
    if der.first() != Some(&0x30) {
        return Err(invalid("Invalid DER signature"));
    }
    let sequence_len = *der
        .get(1)
        .ok_or_else(|| invalid("Truncated DER signature"))? as usize;
    if sequence_len >= 0x80 || sequence_len != der.len() - 2 {
        return Err(invalid("Invalid DER signature length"));
    }

    let mut position = 2;
    let components = [
        read_component(der, &mut position, "r")?,
        read_component(der, &mut position, "s")?,
    ];

    // Right-align each big-endian component into its 32-byte half.
    let mut raw = [0u8; 2 * COMPONENT_SIZE];
    for (half, component) in raw.chunks_exact_mut(COMPONENT_SIZE).zip(components) {
        half[COMPONENT_SIZE - component.len()..].copy_from_slice(component);
    }
    Ok(raw.to_vec())
}

/// Reads the INTEGER at `position` and returns its magnitude without a leading
/// sign byte, advancing `position` past it.
fn read_component<'a>(der: &'a [u8], position: &mut usize, name: &str) -> HsmResult<&'a [u8]> {
    let invalid = |what: &str| {
        HsmError::SigningFailed(format!("Invalid DER signature component {name}: {what}"))
    };
    let byte_at = |index: usize| der.get(index).copied().ok_or_else(|| invalid("truncated"));

    if byte_at(*position)? != 0x02 {
        return Err(invalid("expected an INTEGER"));
    }
    let len = byte_at(*position + 1)? as usize;
    if len == 0 || len >= 0x80 {
        return Err(invalid("bad length"));
    }
    let start = *position + 2;
    let value = der
        .get(start..start + len)
        .ok_or_else(|| invalid("truncated"))?;
    let value = value.strip_prefix(&[0x00]).unwrap_or(value);
    if value.is_empty() || value.len() > COMPONENT_SIZE {
        return Err(invalid("out of range"));
    }
    *position = start + len;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `r = 1`, `s = 1`: the shortest well-formed signature.
    const ONE_ONE: [u8; 8] = [0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01];

    #[test]
    fn components_are_right_aligned() {
        let raw = signature_to_raw(&ONE_ONE).unwrap();
        assert_eq!(raw.len(), 64);
        assert_eq!(&raw[..31], &[0u8; 31]);
        assert_eq!(raw[31], 1);
        assert_eq!(&raw[32..63], &[0u8; 31]);
        assert_eq!(raw[63], 1);
    }

    #[test]
    fn a_sign_padding_byte_is_dropped() {
        // r = 0x80 || 31 x 0x11 (sign byte added by DER), s = 0x22 || 31 x 0x33.
        let mut der = vec![0x30, 0x45, 0x02, 0x21, 0x00];
        der.extend(std::iter::once(0x80).chain([0x11; 31]));
        der.extend([0x02, 0x20]);
        der.extend(std::iter::once(0x22).chain([0x33; 31]));

        let raw = signature_to_raw(&der).unwrap();
        assert_eq!(raw[0], 0x80);
        assert_eq!(&raw[1..32], &[0x11; 31]);
        assert_eq!(raw[32], 0x22);
        assert_eq!(&raw[33..64], &[0x33; 31]);
    }

    #[test]
    fn malformed_signatures_are_errors() {
        // r = 0x00 || 33 x 0xff: one byte wider than a secp256r1 component.
        let mut oversized = vec![0x30, 0x26, 0x02, 0x22, 0x00];
        oversized.extend([0xff; 33]);
        oversized.extend([0x02, 0x01, 0x01]);

        for der in [
            &[][..],
            &[0x30][..],
            &[0x30, 0x06, 0x02][..],
            &[0x31, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01][..], // not a sequence
            &[0x30, 0x05, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01][..], // length too small
            &[0x30, 0x07, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01][..], // length too large
            &[0x30, 0x81, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01][..], // long-form length
            &[0x30, 0x06, 0x03, 0x01, 0x01, 0x02, 0x01, 0x01][..], // not an INTEGER
            &[0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01][..],       // s truncated
            &[0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x00][..], // s is zero
            &[0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x7f, 0x01][..], // s length overruns
        ] {
            let mut with_padding = der.to_vec();
            with_padding.extend([0x02, 0x01, 0x01]);
            for candidate in [der, &with_padding[..]] {
                assert!(
                    matches!(signature_to_raw(candidate), Err(HsmError::SigningFailed(_))),
                    "accepted {candidate:02x?}"
                );
            }
        }
        // Trailing bytes behind the sequence are refused as well.
        let mut trailing = ONE_ONE.to_vec();
        trailing.extend([0x02, 0x01, 0x01]);
        for der in [&oversized[..], &trailing[..]] {
            assert!(
                matches!(signature_to_raw(der), Err(HsmError::SigningFailed(_))),
                "accepted {der:02x?}"
            );
        }
    }
}
