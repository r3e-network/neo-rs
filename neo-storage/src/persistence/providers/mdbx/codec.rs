//! Tagged value encoding and range-bound helpers shared by `MdbxStore` and `MdbxSnapshot`.

use crate::error::{StorageError, StorageResult};
use crate::persistence::providers::static_file::{StaticFileRef, StaticFileStore};

/// Named `MDBX` table storing keyed hot inline values and cold static-file pointers.
pub(crate) const DATA_TABLE_NAME: Option<&str> = Some("data");
/// Named `MDBX` table storing committed metadata (`static_head`, `version`).
pub(crate) const META_TABLE_NAME: Option<&str> = Some("meta");
/// Metadata key holding the authoritative committed [`StaticFileHead`](super::super::static_file::StaticFileHead).
pub(crate) const META_KEY_STATIC_HEAD: &[u8] = b"static_head";
/// Metadata key holding the on-disk schema format version (`u32` LE).
pub(crate) const META_KEY_VERSION: &[u8] = b"version";
/// Metadata key recording the tiering policy chosen when the database was initialized.
pub(crate) const META_KEY_TIERING: &[u8] = b"tiering";
/// `META_KEY_TIERING` value for `TieringPolicy::HybridDefault`.
pub(crate) const TIERING_TAG_HYBRID: u8 = 0;
/// `META_KEY_TIERING` value for `TieringPolicy::ColdLedgerOnly`.
pub(crate) const TIERING_TAG_COLD_LEDGER_ONLY: u8 = 1;
/// `META_KEY_TIERING` value for `TieringPolicy::InlineOnly`.
pub(crate) const TIERING_TAG_INLINE_ONLY: u8 = 2;
/// Schema format version written on initialization.
pub(crate) const SCHEMA_VERSION: u32 = 1;

/// Tag byte marking an inline value stored directly inside `MDBX`.
pub(crate) const TAG_INLINE: u8 = 0x00;
/// Tag byte marking a 16-byte [`StaticFileRef`] pointer into [`StaticFileStore`].
pub(crate) const TAG_STATIC_REF: u8 = 0x01;

/// Borrows a decoded `MDBX` value slice and passes it to `f` without allocating
/// an intermediate `Vec<u8>` for inline values or mmap-backed cold records.
#[inline]
pub(crate) fn with_decoded_tagged_value<R>(
    tagged: &[u8],
    static_files: &StaticFileStore,
    f: impl FnOnce(&[u8]) -> R,
) -> StorageResult<R> {
    let Some((&tag, payload)) = tagged.split_first() else {
        return Err(StorageError::serialization(
            "corrupt empty tagged value in MDBX data table",
        ));
    };
    match tag {
        TAG_INLINE => Ok(f(payload)),
        TAG_STATIC_REF => {
            let ptr = StaticFileRef::decode(payload).ok_or_else(|| {
                StorageError::serialization(format!(
                    "corrupt static file pointer length {} in MDBX",
                    payload.len()
                ))
            })?;
            static_files.with_payload(ptr, f)
        }
        other => Err(StorageError::serialization(format!(
            "unknown MDBX value tag byte {other:#04x}"
        ))),
    }
}

/// Decodes a tagged `MDBX` value into the caller's original payload bytes, reading from
/// `static_files` when the entry carries [`TAG_STATIC_REF`].
pub(crate) fn decode_tagged_value(
    tagged: &[u8],
    static_files: &StaticFileStore,
) -> StorageResult<Vec<u8>> {
    with_decoded_tagged_value(tagged, static_files, <[u8]>::to_vec)
}

/// Returns the logical uncompressed byte length of a tagged value without reading
/// any cold segment file.
pub(crate) fn logical_value_len(tagged: &[u8]) -> StorageResult<u64> {
    let Some((&tag, payload)) = tagged.split_first() else {
        return Err(StorageError::serialization(
            "corrupt empty tagged value in MDBX data table",
        ));
    };
    match tag {
        TAG_INLINE => Ok(payload.len() as u64),
        TAG_STATIC_REF => {
            let ptr = StaticFileRef::decode(payload).ok_or_else(|| {
                StorageError::serialization(format!(
                    "corrupt static file pointer length {} in MDBX",
                    payload.len()
                ))
            })?;
            Ok(u64::from(ptr.len))
        }
        other => Err(StorageError::serialization(format!(
            "unknown MDBX value tag byte {other:#04x}"
        ))),
    }
}

/// Computes the smallest byte slice strictly greater than every key starting with `prefix`.
/// Returns `None` if all bytes in `prefix` are `0xFF`.
pub(crate) fn prefix_successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut upper = prefix.to_vec();
    for i in (0..upper.len()).rev() {
        if upper[i] < u8::MAX {
            upper[i] += 1;
            upper.truncate(i + 1);
            return Some(upper);
        }
    }
    None
}

/// Computes the exclusive upper bound `min(prefix_successor(prefix), prefix_successor(upper_prefix))`
/// for [`bounded_reverse_bounds`](Self), returning `None` for the half-open interval when empty.
pub(crate) fn bounded_reverse_interval(
    key_prefix: Option<&[u8]>,
    upper_bound_prefix: &[u8],
) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let lower = key_prefix.unwrap_or(&[]).to_vec();
    let prefix_upper = key_prefix.and_then(|p| {
        if p.is_empty() {
            None
        } else {
            prefix_successor(p)
        }
    });
    let target_upper = prefix_successor(upper_bound_prefix);
    let upper = match (prefix_upper, target_upper) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    if let Some(upper_bytes) = upper.as_deref()
        && !lower.is_empty()
        && upper_bytes <= lower.as_slice()
    {
        return None;
    }
    Some((lower, upper))
}
