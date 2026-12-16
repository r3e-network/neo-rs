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
/// Schema format version written on initialization.
pub(crate) const SCHEMA_VERSION: u32 = 1;

/// Tag byte marking an inline value stored directly inside `MDBX`.
pub(crate) const TAG_INLINE: u8 = 0x00;
/// Tag byte marking a 16-byte [`StaticFileRef`] pointer into [`StaticFileStore`].
pub(crate) const TAG_STATIC_REF: u8 = 0x01;

/// Decodes a tagged `MDBX` value into the caller's original payload bytes, reading from
/// `static_files` when the entry carries [`TAG_STATIC_REF`].
pub(crate) fn decode_tagged_value(
    tagged: &[u8],
    static_files: &StaticFileStore,
) -> StorageResult<Vec<u8>> {
    let Some((&tag, payload)) = tagged.split_first() else {
        return Err(StorageError::serialization(
            "corrupt empty tagged value in MDBX data table",
        ));
    };
    match tag {
        TAG_INLINE => Ok(payload.to_vec()),
        TAG_STATIC_REF => {
            let ptr = StaticFileRef::decode(payload).ok_or_else(|| {
                StorageError::serialization(format!(
                    "corrupt static file pointer length {} in MDBX",
                    payload.len()
                ))
            })?;
            static_files.read(ptr)
        }
        other => Err(StorageError::serialization(format!(
            "unknown MDBX value tag byte {other:#04x}"
        ))),
    }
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
