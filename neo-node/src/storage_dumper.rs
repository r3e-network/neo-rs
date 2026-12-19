//! Streaming offline contract storage dumper (C# `StorageDumper` parity).
//!
//! Exports live key-value entries from any [`Store`] in JSONL or CSV format
//! using bounded cursor pagination (`seek_limited_bytes`), so large mainnet
//! stores stream cleanly with constant memory.
#![cfg_attr(not(any(test, feature = "full", feature = "mdbx")), allow(dead_code))]

use anyhow::{Context, Result, bail};
use neo_cryptography::Hex;
use neo_storage::persistence::seek_direction::SeekDirection;
use neo_storage::persistence::store::Store;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

/// Default rows fetched per `seek_limited_bytes` page.
pub(crate) const DEFAULT_DUMP_BATCH_SIZE: usize = 1024;

/// Output serialization format for [`dump_storage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DumpFormat {
    /// One JSON object per line (`{"contract_id":...,"key":"...","value":"..."}`).
    Jsonl,
    /// CSV header + rows (`contract_id,key_hex,value_hex`).
    Csv,
}

impl DumpFormat {
    /// Parses `"jsonl"` or `"csv"` (case-insensitive).
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        if raw.eq_ignore_ascii_case("jsonl") {
            Ok(Self::Jsonl)
        } else if raw.eq_ignore_ascii_case("csv") {
            Ok(Self::Csv)
        } else {
            bail!("unsupported storage dump format '{raw}'; expected 'jsonl' or 'csv'")
        }
    }
}

/// Filter and pagination controls for [`dump_storage`].
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DumpOptions {
    /// Output format (`jsonl` or `csv`).
    pub(crate) format: Option<DumpFormat>,
    /// Optional contract ID filter (4-byte little-endian prefix).
    pub(crate) contract_id: Option<i32>,
    /// Optional maximum number of rows to export.
    pub(crate) limit: Option<usize>,
}

/// Summary counters returned after a completed dump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DumpReport {
    /// Number of entries written.
    pub(crate) entries_written: u64,
    /// Approximate raw payload bytes serialized (keys + values).
    pub(crate) raw_bytes: u64,
}

/// Streams storage entries from `store` into `output_path`.
pub(crate) fn dump_storage(
    store: &dyn Store,
    output_path: &Path,
    options: DumpOptions,
) -> Result<DumpReport> {
    let format = options.format.unwrap_or(DumpFormat::Jsonl);
    let prefix: Option<[u8; 4]> = options.contract_id.map(i32::to_le_bytes);
    let snap = store.snapshot();
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create dump directory '{}'", parent.display()))?;
    }
    let file = File::create(output_path)
        .with_context(|| format!("failed to create storage dump '{}'", output_path.display()))?;
    let res = (|| -> Result<DumpReport> {
        let mut writer = BufWriter::new(file);

        if format == DumpFormat::Csv {
            writeln!(writer, "contract_id,key_hex,value_hex")?;
        }

        let mut entries_written = 0u64;
        let mut raw_bytes = 0u64;
        let mut cursor: Option<Vec<u8>> = None;
        let max_rows = options.limit.unwrap_or(usize::MAX);

        while (entries_written as usize) < max_rows {
            let remaining = max_rows - entries_written as usize;
            let page_limit = remaining.min(DEFAULT_DUMP_BATCH_SIZE);
            let page = snap.seek_limited_bytes(
                prefix.as_ref().map(|p| p.as_slice()),
                cursor.as_deref(),
                SeekDirection::Forward,
                page_limit,
            );
            if page.is_empty() {
                break;
            }
            let fetched = page.len();
            let mut last_key = None;

            for (key, value) in page {
                let (cid, suffix) = if key.len() >= 4 {
                    (
                        i32::from_le_bytes([key[0], key[1], key[2], key[3]]),
                        &key[4..],
                    )
                } else {
                    (0, key.as_slice())
                };
                let key_hex = Hex::encode(suffix);
                let value_hex = Hex::encode(&value);
                match format {
                    DumpFormat::Jsonl => {
                        writeln!(
                            writer,
                            "{{\"contract_id\":{cid},\"key\":\"{key_hex}\",\"value\":\"{value_hex}\"}}"
                        )?;
                    }
                    DumpFormat::Csv => {
                        writeln!(writer, "{cid},{key_hex},{value_hex}")?;
                    }
                }
                raw_bytes = raw_bytes.saturating_add((key.len() + value.len()) as u64);
                entries_written = entries_written.saturating_add(1);
                last_key = Some(key);
            }

            if fetched < page_limit {
                break;
            }
            cursor = last_key;
        }

        writer.flush()?;
        Ok(DumpReport {
            entries_written,
            raw_bytes,
        })
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(output_path);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_storage::persistence::StoreCache;
    use neo_storage::persistence::providers::MemoryStore;
    use neo_storage::types::{StorageItem, StorageKey};
    use std::sync::Arc;

    fn seed_store() -> Arc<dyn Store> {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut cache = StoreCache::new_from_snapshot(store.snapshot());
        cache
            .try_add(
                StorageKey::new(-6, vec![20, 0x01]),
                StorageItem::from_bytes(vec![0xAA, 0xBB]),
            )
            .expect("add gas");
        cache
            .try_add(
                StorageKey::new(7, vec![0x10, 0x02]),
                StorageItem::from_bytes(vec![0xCC]),
            )
            .expect("add contract");
        cache
            .try_add(
                StorageKey::new(7, vec![0x10, 0x03]),
                StorageItem::from_bytes(vec![0xDD]),
            )
            .expect("add contract 2");
        cache.try_commit().expect("commit");
        store
    }

    #[test]
    fn dumps_jsonl_and_csv_with_contract_filter_and_limit() {
        let store = seed_store();
        let dir = std::env::temp_dir().join(format!("neo-storage-dumper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");

        let jsonl_path = dir.join("dump.jsonl");
        let report = dump_storage(
            store.as_ref(),
            &jsonl_path,
            DumpOptions {
                format: Some(DumpFormat::Jsonl),
                contract_id: Some(7),
                limit: Some(1),
            },
        )
        .expect("jsonl dump");
        assert_eq!(report.entries_written, 1);
        let text = std::fs::read_to_string(&jsonl_path).expect("read jsonl");
        let parsed: serde_json::Value = serde_json::from_str(text.trim()).expect("valid jsonl");
        assert_eq!(parsed["contract_id"], 7);
        assert_eq!(parsed["key"], "1002");
        assert_eq!(parsed["value"], "cc");

        let csv_path = dir.join("dump.csv");
        let csv_report = dump_storage(
            store.as_ref(),
            &csv_path,
            DumpOptions {
                format: Some(DumpFormat::Csv),
                contract_id: None,
                limit: None,
            },
        )
        .expect("csv dump");
        assert_eq!(csv_report.entries_written, 3);
        let csv_text = std::fs::read_to_string(&csv_path).expect("read csv");
        assert_eq!(csv_text.lines().count(), 4);
        assert!(csv_text.starts_with("contract_id,key_hex,value_hex\n"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
