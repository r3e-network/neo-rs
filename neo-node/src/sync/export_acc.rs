//! Offline Neo N3 `.acc` block-package exporter (reverse of `--import-acc`).
//!
//! Writes the canonical Neo N3 `.acc` stream layout:
//! `[start_index: u32 LE][count: u32 LE]([block_len: u32 LE][serialized_block])*`
//! for any inclusive height interval `[start, end]`, enabling offline archival,
//! NeoFS distribution, and parity checks against C# `neo-cli`.
#![cfg_attr(not(any(test, feature = "full", feature = "mdbx")), allow(dead_code))]

use anyhow::{Context, Result, bail};
use neo_execution::LedgerContract;
use neo_execution::native::ledger_contract::HashOrIndex;
use neo_primitives::codec::{BinaryWriter, Serializable};
use neo_storage::persistence::{StoreCache, store::Store};
use std::io::{BufWriter, Write};
use std::path::Path;

/// Summary of an exported `.acc` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExportAccReport {
    /// First exported block height.
    pub(crate) start_height: u32,
    /// Total exported blocks.
    pub(crate) block_count: u32,
    /// Total bytes written to disk.
    pub(crate) bytes_written: u64,
}

/// Exports blocks `start..=end` from `store` into `output_path` in standard Neo `.acc` format.
pub(crate) fn export_acc_range(
    store: &dyn Store,
    start: u32,
    end: u32,
    output_path: &Path,
) -> Result<ExportAccReport> {
    if start > end {
        bail!("export-acc invalid range: start ({start}) > end ({end})");
    }
    let count = end
        .checked_sub(start)
        .and_then(|d| d.checked_add(1))
        .context("export-acc block count overflow")?;

    let snapshot = store.snapshot();
    let cache = StoreCache::new_from_snapshot(snapshot);
    let ledger = LedgerContract::new();

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create export parent dir {}", parent.display()))?;
    }
    let file = std::fs::File::create(output_path)
        .with_context(|| format!("create export file {}", output_path.display()))?;
    let res = (|| -> Result<ExportAccReport> {
        let mut writer = BufWriter::new(file);

        writer.write_all(&start.to_le_bytes())?;
        writer.write_all(&count.to_le_bytes())?;
        let mut bytes_written = 8u64;

        let mut bw = BinaryWriter::with_capacity(4096);
        for height in start..=end {
            let block = ledger
                .get_block(&cache, HashOrIndex::Index(height))
                .with_context(|| format!("read block {height} for export-acc"))?
                .with_context(|| format!("missing block {height} in store for export-acc"))?;
            let payload_block = block;
            bw.clear();
            payload_block
                .serialize(&mut bw)
                .map_err(|e| anyhow::anyhow!("serialize block {height}: {e}"))?;
            let payload = bw.as_bytes();
            let len = u32::try_from(payload.len())
                .with_context(|| format!("block {height} exceeds u32 length"))?;
            writer.write_all(&len.to_le_bytes())?;
            writer.write_all(payload)?;
            bytes_written = bytes_written.saturating_add(4 + payload.len() as u64);
        }
        writer.flush()?;
        Ok(ExportAccReport {
            start_height: start,
            block_count: count,
            bytes_written,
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
    use neo_primitives::codec::MemoryReader;
    use neo_protocol::ProtocolSettings;
    use neo_protocol::payloads::Block as PayloadBlock;
    use neo_system::NeoSystem;

    #[tokio::test]
    async fn export_acc_round_trips_genesis_block_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("chain.0.acc");
        let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).expect("system");
        let report = export_acc_range(system.store().as_ref(), 0, 0, &out).expect("export");
        assert_eq!(report.start_height, 0);
        assert_eq!(report.block_count, 1);

        let raw = std::fs::read(&out).expect("read acc");
        assert_eq!(u32::from_le_bytes(raw[0..4].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(raw[4..8].try_into().unwrap()), 1);
        let blk_len = u32::from_le_bytes(raw[8..12].try_into().unwrap()) as usize;
        let mut reader = MemoryReader::new(&raw[12..12 + blk_len]);
        let decoded =
            <PayloadBlock as Serializable>::deserialize(&mut reader).expect("deserialize");
        assert_eq!(decoded.hash(), system.genesis_block().hash());
        system.shutdown().await.expect("shutdown");
    }
}
