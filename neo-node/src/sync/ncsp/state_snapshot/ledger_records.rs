//! Compact ledger hash-only records and conflict stubs.

use super::constants::{HASH_KEY_SUFFIX, LEDGER_ID, PREFIX_TRANSACTION, STUB_KEY_SUFFIX};
use anyhow::{Result, bail};
use neo_execution::LedgerContract;
use neo_primitives::{UInt160, UInt256};
use neo_storage::StorageKey;
use neo_storage::persistence::{SeekDirection, StoreSnapshot};
use rayon::slice::ParallelSliceMut;

const LEDGER_PAGE_ROWS: usize = 1024;

pub(in crate::sync::ncsp) fn collect_compact_ledger(
    snapshot: &dyn StoreSnapshot,
    window_start: u32,
) -> Result<(
    Vec<crate::sync::ncsp::window_codec::HistoricalHash>,
    Vec<crate::sync::ncsp::window_codec::ConflictStub>,
)> {
    let prefix = StorageKey::create(LEDGER_ID, PREFIX_TRANSACTION).to_array();
    let mut historical = Vec::new();
    let mut stubs = Vec::new();
    // StoreCache::find materializes the entire transaction table, including
    // full bodies. Both MDBX and MemoryStore can page the same pinned view.
    let mut cursor: Option<Vec<u8>> = None;
    'pages: loop {
        let mut page = snapshot.seek_limited_bytes(
            Some(&prefix),
            cursor.as_deref(),
            SeekDirection::Forward,
            LEDGER_PAGE_ROWS,
        );
        for (key, value) in &page {
            if !key.starts_with(&prefix) {
                break 'pages;
            }
            let suffix = &key[4..];
            if suffix.len() == HASH_KEY_SUFFIX {
                let hash = UInt256::from_bytes(&suffix[1..])
                    .map_err(|e| anyhow::anyhow!("ledger transaction hash: {e}"))?;
                if let Some(record) = LedgerContract::decode_transaction_confirmation(value)
                    .map_err(|e| anyhow::anyhow!("read transaction state: {e}"))?
                {
                    let height = record.block_index;
                    if height != 0 && height < window_start {
                        historical
                            .push(crate::sync::ncsp::window_codec::HistoricalHash { hash, height });
                    }
                }
            } else if suffix.len() == STUB_KEY_SUFFIX {
                let hash = UInt256::from_bytes(&suffix[1..33])
                    .map_err(|e| anyhow::anyhow!("conflict hash: {e}"))?;
                let signer = UInt160::from_bytes(&suffix[33..])
                    .map_err(|e| anyhow::anyhow!("conflict signer: {e}"))?;
                let height = stub_height(value)?;
                if height >= window_start {
                    stubs.push(crate::sync::ncsp::window_codec::ConflictStub {
                        hash,
                        signer,
                        height,
                    });
                }
            }
        }
        // Forward seeks resume strictly after this key, including signer
        // suffixes which may share the preceding transaction's entire hash.
        let Some((last_key, _)) = page.pop() else {
            break;
        };
        cursor = Some(last_key);
    }
    // Each transaction key is unique. The wire format orders hashes by
    // numeric value rather than the storage engine's little-endian bytes.
    historical.par_sort_unstable_by(|a, b| a.hash.cmp(&b.hash));
    Ok((historical, stubs))
}

pub(in crate::sync::ncsp) fn stub_height(bytes: &[u8]) -> Result<u32> {
    if bytes.first().copied() == Some(0x02) && bytes.len() == 5 {
        return Ok(u32::from_le_bytes(bytes[1..5].try_into().unwrap()));
    }
    if bytes.first().copied() == Some(0x41) && bytes.get(1).copied() == Some(1) {
        let mut pos = 2usize;
        if bytes.get(pos).copied() != Some(0x21) {
            bail!("conflict stub is missing the block-index integer");
        }
        pos += 1;
        let len = *bytes
            .get(pos)
            .ok_or_else(|| anyhow::anyhow!("truncated conflict stub"))? as usize;
        if len > 32 {
            bail!("conflict stub integer exceeds 32 bytes");
        }
        pos += 1;
        if pos.checked_add(len) != Some(bytes.len()) {
            bail!("malformed or trailing conflict stub bytes");
        }
        let raw = &bytes[pos..];
        if raw.is_empty() {
            return Ok(0);
        }
        if (raw[len - 1] & 0x80) != 0 {
            bail!("negative conflict stub block index");
        }
        let mut sig = len;
        while sig > 0 && raw[sig - 1] == 0 {
            sig -= 1;
        }
        if sig > 4 {
            bail!("conflict stub block index exceeds u32::MAX");
        }
        let mut buf = [0u8; 4];
        buf[..sig].copy_from_slice(&raw[..sig]);
        return Ok(u32::from_le_bytes(buf));
    }
    bail!("unrecognized conflict stub encoding")
}

pub(super) fn conflict_stub_bytes(height: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.push(0x41);
    out.push(0x01);
    out.push(0x21);
    if height == 0 {
        out.push(0);
        return out;
    }
    let raw = height.to_le_bytes();
    let sig_len = 4 - (height.leading_zeros() as usize / 8);
    let need_sign_pad = (raw[sig_len - 1] & 0x80) != 0;
    out.push((sig_len + usize::from(need_sign_pad)) as u8);
    out.extend_from_slice(&raw[..sig_len]);
    if need_sign_pad {
        out.push(0);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_storage::StorageItem;
    use neo_storage::persistence::{
        DeltaRecordingStore, StoreCache, providers::MemoryStore, store::Store,
    };
    use std::sync::Arc;

    fn check_ledger_scan(store: Arc<dyn Store>) {
        let ledger = LedgerContract::new();
        let mut cache = StoreCache::new(Arc::clone(&store));
        let window = LEDGER_PAGE_ROWS as u32 + 1;
        let hash_at = |height: u32| {
            let mut bytes = [0; 32];
            bytes[..4].copy_from_slice(&height.to_le_bytes());
            UInt256::from(bytes)
        };
        // Storage byte order differs from NCSP numeric order across 255/256.
        for height in 0..=window {
            let (key, item) = ledger
                .encode_transaction_hash_only_entry(&hash_at(height), height)
                .unwrap();
            cache.try_update(key, item).unwrap();
        }
        let hash = UInt256::from([0xff; 32]);
        cache
            .try_update(
                ledger.transaction_storage_key(&hash),
                StorageItem::from_bytes(conflict_stub_bytes(1)),
            )
            .unwrap();
        let mut legacy = vec![2];
        legacy.extend_from_slice(&window.to_le_bytes());
        for (n, value) in [
            (3, conflict_stub_bytes(window + 1)),
            (2, legacy),
            (1, conflict_stub_bytes(window - 1)),
        ] {
            let key = StorageKey::create_with_uint256_uint160(
                LEDGER_ID,
                PREFIX_TRANSACTION,
                &hash,
                &UInt160::from([n; 20]),
            );
            cache
                .try_update(key, StorageItem::from_bytes(value))
                .unwrap();
        }
        cache.try_commit().unwrap();

        let snapshot = store.try_snapshot().unwrap();
        let (history, stubs) = collect_compact_ledger(snapshot.as_ref(), window).unwrap();
        assert_eq!(history.len(), LEDGER_PAGE_ROWS);
        for (row, height) in history.iter().zip(1..window) {
            assert_eq!((row.hash, row.height), (hash_at(height), height));
        }
        assert_eq!(stubs.len(), 2);
        for (row, n) in stubs.iter().zip([2, 3]) {
            assert_eq!(row.signer, UInt160::from([n; 20]));
            assert_eq!(row.hash, hash);
            assert_eq!(row.height, window + u32::from(n - 2));
        }
    }

    #[test]
    fn compact_ledger_scan_preserves_window_boundaries_and_wire_order() {
        check_ledger_scan(Arc::new(MemoryStore::new()));
        check_ledger_scan(Arc::new(DeltaRecordingStore::new()));
    }

    #[cfg(feature = "mdbx")]
    #[test]
    fn compact_ledger_scan_preserves_window_boundaries_on_mdbx() {
        use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStore};
        let dir = tempfile::tempdir().unwrap();
        let mut config = MdbxConfig::default();
        config.storage.path = dir.path().to_owned();
        check_ledger_scan(Arc::new(MdbxStore::open(&config).unwrap()));
    }

    #[test]
    fn compact_ledger_scan_stays_pinned_and_reports_malformed_rows() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let original = store.try_snapshot().unwrap();
        for (len, reason) in [
            (STUB_KEY_SUFFIX, "conflict stub"),
            (HASH_KEY_SUFFIX, "transaction state"),
        ] {
            let mut cache = StoreCache::new(Arc::clone(&store));
            let key = StorageKey::new(LEDGER_ID, vec![PREFIX_TRANSACTION; len]);
            cache
                .try_update(key, StorageItem::from_slice(&[3]))
                .unwrap();
            cache.try_commit().unwrap();
            let err = collect_compact_ledger(store.snapshot().as_ref(), 2).unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
        }
        let (history, stubs) = collect_compact_ledger(original.as_ref(), 2).unwrap();
        assert!(history.is_empty() && stubs.is_empty());
    }

    #[test]
    fn stub_height_rejects_trailing_negative_and_overflow() {
        assert_eq!(stub_height(&conflict_stub_bytes(7)).unwrap(), 7);
        assert_eq!(stub_height(&[0x02, 7, 0, 0, 0]).unwrap(), 7);
        assert!(stub_height(&[0x02, 7, 0, 0, 0, 0xaa]).is_err());
        assert!(stub_height(&[0x41, 1, 0x21, 1, 1, 0xaa]).is_err());
        assert!(stub_height(&[0x41, 1, 0x21, 1, 0xff]).is_err());
        assert!(stub_height(&[0x41, 1, 0x21, 5, 1, 0, 0, 0, 1]).is_err());
        let mut over32 = vec![0x41, 1, 0x21, 33];
        over32.extend(std::iter::repeat_n(0, 33));
        assert!(stub_height(&over32).is_err());
    }
}
