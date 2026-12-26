//! Named multi-DBI routing, `MDBX_INTEGERKEY` height-index encoding, tagged value
//! encoding, and range-bound helpers shared by `MdbxStore` and `MdbxSnapshot`.

use crate::error::{StorageError, StorageResult};
use crate::persistence::providers::static_file::{StaticFileRef, StaticFileStore};

/// Named `MDBX` table storing hot mutable contract plain state (`id != -4 && id != i32::MIN`).
pub(crate) const STATE_TABLE_NAME: Option<&str> = Some("state");
/// Named `MDBX` table (`MDBX_INTEGERKEY`) mapping `u32` block height (native-endian) to block hash.
pub(crate) const LEDGER_HASH_IDX_TABLE_NAME: Option<&str> = Some("ledger_hash_idx");
/// Named `MDBX` table storing remaining `LedgerContract` (`-4`) entries (blocks, txs, current block).
pub(crate) const LEDGER_TABLE_NAME: Option<&str> = Some("ledger");
/// Named `MDBX` table storing `StateService` (`i32::MIN`) roots, `PathTrie` nodes, and journal entries.
pub(crate) const MPT_TABLE_NAME: Option<&str> = Some("mpt");
/// Named `MDBX` table storing auxiliary/raw keys shorter than 4 bytes.
pub(crate) const OTHER_TABLE_NAME: Option<&str> = Some("other");
/// Named `MDBX` table storing committed metadata (`static_head`, `version`, `tiering`).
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
/// Schema format version written on initialization (v2: native multi-DBI + `MDBX_INTEGERKEY`).
pub(crate) const SCHEMA_VERSION: u32 = 2;

/// Little-endian contract ID prefix for `LedgerContract` (`-4i32`).
pub(crate) const LEDGER_ID_LE: [u8; 4] = (-4i32).to_le_bytes();
/// Little-endian contract ID prefix for `StateService` (`i32::MIN`).
pub(crate) const STATE_SERVICE_ID_LE: [u8; 4] = i32::MIN.to_le_bytes();
/// `LedgerContract::PREFIX_BLOCK_HASH` (`0x09`).
pub(crate) const LEDGER_PREFIX_BLOCK_HASH: u8 = 0x09;
/// Canonical 5-byte prefix for `LedgerContract` block-hash-by-index keys (`[-4 LE, 0x09]`).
pub(crate) const LEDGER_HASH_PREFIX: [u8; 5] = [
    LEDGER_ID_LE[0],
    LEDGER_ID_LE[1],
    LEDGER_ID_LE[2],
    LEDGER_ID_LE[3],
    LEDGER_PREFIX_BLOCK_HASH,
];
/// Exact byte length of a canonical `LedgerContract` block-hash-by-index key.
pub(crate) const LEDGER_HASH_KEY_LEN: usize = 9;

/// Logical data sub-tables inside the v2 multi-DBI `MDBX` environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum DataTable {
    /// Hot contract plain state (`len >= 4`, `contract_id != -4 && contract_id != i32::MIN`).
    State = 0,
    /// `MDBX_INTEGERKEY` block-hash index (`[-4 LE, 0x09, height_be(4)]` stored as `height_ne(4)`).
    LedgerHashIdx = 1,
    /// `LedgerContract` (`-4`) entries other than canonical 9-byte `PREFIX_BLOCK_HASH` keys.
    Ledger = 2,
    /// `StateService` (`i32::MIN`) roots, `PathTrie` nodes, and pending changesets.
    Mpt = 3,
    /// Auxiliary raw keys shorter than 4 bytes.
    Other = 4,
}

pub(crate) const ALL_DATA_TABLES: [DataTable; 5] = [
    DataTable::State,
    DataTable::LedgerHashIdx,
    DataTable::Ledger,
    DataTable::Mpt,
    DataTable::Other,
];

/// Stack-allocated list of candidate [`DataTable`]s matching a logical prefix.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TableSet {
    items: [DataTable; 5],
    len: usize,
}

impl TableSet {
    #[inline]
    const fn empty() -> Self {
        Self {
            items: ALL_DATA_TABLES,
            len: 0,
        }
    }

    #[inline]
    fn push(&mut self, table: DataTable) {
        self.items[self.len] = table;
        self.len += 1;
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[DataTable] {
        &self.items[..self.len]
    }
}

/// Cached `MDBX_dbi` handles for all 6 named v2 tables.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MdbxTables {
    pub(crate) state: mdbx_sys::MDBX_dbi,
    pub(crate) ledger_hash_idx: mdbx_sys::MDBX_dbi,
    pub(crate) ledger: mdbx_sys::MDBX_dbi,
    pub(crate) mpt: mdbx_sys::MDBX_dbi,
    pub(crate) other: mdbx_sys::MDBX_dbi,
    pub(crate) meta: mdbx_sys::MDBX_dbi,
}

impl MdbxTables {
    #[inline]
    pub(crate) const fn dbi(self, table: DataTable) -> mdbx_sys::MDBX_dbi {
        match table {
            DataTable::State => self.state,
            DataTable::LedgerHashIdx => self.ledger_hash_idx,
            DataTable::Ledger => self.ledger,
            DataTable::Mpt => self.mpt,
            DataTable::Other => self.other,
        }
    }
}

/// Routes a logical `Store` key to its owning [`DataTable`].
#[inline]
pub(crate) fn classify_data_key(key: &[u8]) -> DataTable {
    if key.len() < 4 {
        return DataTable::Other;
    }
    let id_prefix: [u8; 4] = [key[0], key[1], key[2], key[3]];
    if id_prefix == STATE_SERVICE_ID_LE {
        DataTable::Mpt
    } else if id_prefix == LEDGER_ID_LE {
        if key.len() == LEDGER_HASH_KEY_LEN && key[4] == LEDGER_PREFIX_BLOCK_HASH {
            DataTable::LedgerHashIdx
        } else {
            DataTable::Ledger
        }
    } else {
        DataTable::State
    }
}

/// 4-byte-aligned key buffer for `MDBX_INTEGERKEY` (`ledger_hash_idx`) lookups.
///
/// `libmdbx` requires `MDBX_INTEGERKEY` key pointers to be 4-byte aligned and
/// dereferences them as `uint32_t` (enforcing alignment via `ASSERT` when
/// `MDBX_FORCE_ASSERTIONS` is active).
#[repr(C, align(4))]
#[derive(Clone, Copy, Default)]
pub(crate) struct AlignedU32Key([u8; 4]);

impl AlignedU32Key {
    #[inline]
    pub(crate) fn from_u32_ne(value: u32) -> Self {
        Self(value.to_ne_bytes())
    }

    #[inline]
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// Encodes a logical key into its physical `MDBX` key bytes without heap allocation.
#[inline]
pub(crate) fn encode_physical_key<'a>(
    table: DataTable,
    logical: &'a [u8],
    scratch: &'a mut AlignedU32Key,
) -> &'a [u8] {
    if table == DataTable::LedgerHashIdx {
        let height = u32::from_be_bytes([logical[5], logical[6], logical[7], logical[8]]);
        *scratch = AlignedU32Key::from_u32_ne(height);
        scratch.as_bytes()
    } else {
        logical
    }
}

/// Reconstructs the canonical 9-byte logical key from a 4-byte native-endian `ledger_hash_idx` key.
#[inline]
pub(crate) fn decode_hash_idx_logical_key(phys: &[u8]) -> [u8; LEDGER_HASH_KEY_LEN] {
    debug_assert_eq!(phys.len(), 4);
    let height = u32::from_ne_bytes([phys[0], phys[1], phys[2], phys[3]]);
    let be = height.to_be_bytes();
    [
        LEDGER_ID_LE[0],
        LEDGER_ID_LE[1],
        LEDGER_ID_LE[2],
        LEDGER_ID_LE[3],
        LEDGER_PREFIX_BLOCK_HASH,
        be[0],
        be[1],
        be[2],
        be[3],
    ]
}

/// Borrows the logical key bytes for any `(DataTable, physical_key)` pair without allocating.
#[inline]
pub(crate) fn with_logical_key<R>(table: DataTable, phys: &[u8], f: impl FnOnce(&[u8]) -> R) -> R {
    if table == DataTable::LedgerHashIdx {
        let buf = decode_hash_idx_logical_key(phys);
        f(&buf)
    } else {
        f(phys)
    }
}

/// Returns the minimal set of [`DataTable`]s that can contain keys starting with `prefix`.
#[inline]
pub(crate) fn tables_for_prefix(prefix: Option<&[u8]>) -> TableSet {
    let mut set = TableSet::empty();
    let Some(p) = prefix.filter(|p| !p.is_empty()) else {
        for t in ALL_DATA_TABLES {
            set.push(t);
        }
        return set;
    };
    if p.len() < 4 {
        set.push(DataTable::State);
        if LEDGER_ID_LE.starts_with(p) {
            set.push(DataTable::LedgerHashIdx);
            set.push(DataTable::Ledger);
        }
        if STATE_SERVICE_ID_LE.starts_with(p) {
            set.push(DataTable::Mpt);
        }
        set.push(DataTable::Other);
        return set;
    }
    let id_prefix: [u8; 4] = [p[0], p[1], p[2], p[3]];
    if id_prefix == STATE_SERVICE_ID_LE {
        set.push(DataTable::Mpt);
    } else if id_prefix == LEDGER_ID_LE {
        if p.len() == 4 || (p.len() <= LEDGER_HASH_KEY_LEN && p[4] == LEDGER_PREFIX_BLOCK_HASH) {
            set.push(DataTable::LedgerHashIdx);
        }
        set.push(DataTable::Ledger);
    } else {
        set.push(DataTable::State);
    }
    set
}

/// Returns the smallest `u32` block height whose canonical 9-byte key is `>= bound`,
/// or `None` if no `ledger_hash_idx` entry can be `>= bound`.
pub(crate) fn hash_idx_lower_inclusive(bound: &[u8]) -> Option<u32> {
    let n = bound.len().min(LEDGER_HASH_PREFIX.len());
    match bound[..n].cmp(&LEDGER_HASH_PREFIX[..n]) {
        std::cmp::Ordering::Less => Some(0),
        std::cmp::Ordering::Greater => None,
        std::cmp::Ordering::Equal => {
            if bound.len() <= LEDGER_HASH_PREFIX.len() {
                Some(0)
            } else if bound.len() <= LEDGER_HASH_KEY_LEN {
                let mut be = [0u8; 4];
                let tail = &bound[LEDGER_HASH_PREFIX.len()..];
                be[..tail.len()].copy_from_slice(tail);
                Some(u32::from_be_bytes(be))
            } else {
                let h = u32::from_be_bytes([bound[5], bound[6], bound[7], bound[8]]);
                h.checked_add(1)
            }
        }
    }
}

/// Maps a logical exclusive upper bound into `ledger_hash_idx` numeric space:
/// - `None`: no `ledger_hash_idx` entry is strictly `< upper` (empty range),
/// - `Some(None)`: every `ledger_hash_idx` entry is strictly `< upper`,
/// - `Some(Some(u))`: entries with `height < u` are strictly `< upper`.
pub(crate) fn hash_idx_upper_exclusive(upper: &[u8]) -> Option<Option<u32>> {
    let n = upper.len().min(LEDGER_HASH_PREFIX.len());
    match upper[..n].cmp(&LEDGER_HASH_PREFIX[..n]) {
        std::cmp::Ordering::Less => None,
        std::cmp::Ordering::Greater => Some(None),
        std::cmp::Ordering::Equal => {
            if upper.len() <= LEDGER_HASH_PREFIX.len() {
                None
            } else if upper.len() <= LEDGER_HASH_KEY_LEN {
                let mut be = [0u8; 4];
                let tail = &upper[LEDGER_HASH_PREFIX.len()..];
                be[..tail.len()].copy_from_slice(tail);
                let h = u32::from_be_bytes(be);
                (h != 0).then_some(Some(h))
            } else {
                let h = u32::from_be_bytes([upper[5], upper[6], upper[7], upper[8]]);
                Some(h.checked_add(1))
            }
        }
    }
}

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

/// Returns the logical uncompressed byte length of a tagged value.
///
/// Uncompressed static records resolve in O(1) without reading the segment file;
/// Zstd-compressed static records resolve their decompressed length (falling back
/// to the stored length if the cold segment has been pruned).
pub(crate) fn logical_value_len(
    tagged: &[u8],
    static_files: &StaticFileStore,
) -> StorageResult<u64> {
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
            if ptr.is_zstd() {
                match static_files.with_payload(ptr, |decoded| decoded.len() as u64) {
                    Ok(len) => Ok(len),
                    Err(StorageError::KeyNotFound { .. }) => Ok(u64::from(ptr.stored_byte_len())),
                    Err(err) => Err(err),
                }
            } else {
                Ok(u64::from(ptr.stored_byte_len()))
            }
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
