//! Strict logical store whitelist. A snapshot does not carry host files,
//! signing or recovery records, in-progress flags, or asynchronous journals.

use super::format::{Manifest, Section};
use super::*;
use crate::sync::ncsp::state_snapshot::constants::PREFIX_NCSP_IMPORT_IN_PROGRESS;
use neo_execution::native::TemporaryStorage;
use neo_execution::native::ledger_contract::{
    PREFIX_BLOCK, PREFIX_BLOCK_HASH, PREFIX_CURRENT_BLOCK, PREFIX_LAST_HEADER_WITH_SCRIPT,
    PREFIX_TRANSACTION,
};
use neo_execution::stateless::STATE_ROOT_STORAGE_ID;
use neo_primitives::constants::{MAX_STORAGE_KEY_SIZE, MAX_STORAGE_VALUE_SIZE};
use neo_protocol::Hardfork;
use neo_system::state_reads::StateReadsSnapshotAudit;
use neo_system::state_service::record_schema;

fn read_height(raw: &[u8]) -> Result<u32> {
    Ok(u32::from_be_bytes(
        raw.try_into().context("invalid stored height")?,
    ))
}

fn id(key: &[u8]) -> Result<i32> {
    Ok(i32::from_le_bytes(
        *key.first_chunk().context("short primary store key")?,
    ))
}

/// The path-based trie is derived anew on a pruned receiver. An archive
/// receiver needs the complete hash-addressed node set from an archive.
pub(super) fn trie_key(key: &[u8]) -> bool {
    key.starts_with(&STATE_ROOT_STORAGE_ID.to_le_bytes()) && key.get(4) == Some(&0xf1)
}

pub(super) fn skip_export(key: &[u8], full: bool) -> bool {
    (!full && trie_key(key)) || (key.len() == 5 && key == SnapshotHistory::key().to_array())
}

/// TemporaryStorage adds metadata around the caller's bounded key and value.
/// Expiry is swept in batches, so old timestamps alone do not invalidate a row.
fn check_temporary_storage(suffix: &[u8], value: &[u8]) -> Result<()> {
    match suffix {
        // Record || contractId (i32 LE) || key -> validTill (u64 BE) || value
        [0x01, entry @ ..] => ensure!(
            (4..=4 + MAX_STORAGE_KEY_SIZE).contains(&entry.len())
                && (8..=8 + MAX_STORAGE_VALUE_SIZE).contains(&value.len()),
            "invalid NCSP TemporaryStorage record"
        ),
        // ValidTill || validTill (u64 BE) || contractId (i32 LE) || key -> empty
        [0x02, index @ ..] => ensure!(
            (12..=12 + MAX_STORAGE_KEY_SIZE).contains(&index.len()) && value.is_empty(),
            "invalid NCSP TemporaryStorage expiration index"
        ),
        _ => bail!("unknown NCSP TemporaryStorage key"),
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Audit {
    before_huyao: bool,
    blocks: u64,
    block_indexes: u64,
    pub(super) retained_bodies: u64,
    pub(super) latest_signed: Option<u32>,
    receipts: u64,
    tx_receipts: u64,
    reads: StateReadsSnapshotAudit,
    archive: archive::Coverage,
    pub(super) digests: commitment::Commitments,
}

impl Audit {
    /// Offline inspection has no trusted fork schedule and checks structure only.
    pub(super) fn for_chain(settings: &ProtocolSettings, height: u32) -> Self {
        Self {
            before_huyao: !settings.is_hardfork_enabled(Hardfork::HfHuyao, height),
            ..Self::default()
        }
    }

    pub(super) fn observe(
        &mut self,
        manifest: &Manifest,
        section: Section,
        key: &[u8],
        value: &[u8],
    ) -> Result<()> {
        ensure!(
            (1..=1024).contains(&key.len()),
            "invalid indexed NCSP key length"
        );
        let h = &manifest.history;
        match section {
            Section::Chain => self.check_primary(h, key, value)?,
            Section::Logs => {
                ApplicationLogsService::verify_snapshot_record(key, value, h.height)
                    .map_err(anyhow::Error::msg)?;
                self.receipts +=
                    u64::from(ApplicationLogsService::snapshot_block_hash(key).is_some());
                self.tx_receipts +=
                    u64::from(ApplicationLogsService::snapshot_transaction_hash(key).is_some());
                if let Some((height, _)) = ApplicationLogsService::snapshot_anchor(key, value) {
                    ensure!(
                        h.compact_through.is_some_and(|cutoff| height <= cutoff),
                        "unreported compact history in ApplicationLogs"
                    );
                }
            }
            Section::Tokens => TokensTrackerService::verify_snapshot_record(key, value, h.height)
                .map_err(anyhow::Error::msg)?,
            Section::Reads => self
                .reads
                .observe(key, value, h.height)
                .map_err(anyhow::Error::msg)?,
        }
        let is_state = section == Section::Chain && !matches!(id(key)?, -4 | STATE_ROOT_STORAGE_ID);
        self.digests.observe(section, key, value, is_state)
    }

    fn check_primary(&mut self, h: &SnapshotHistory, key: &[u8], value: &[u8]) -> Result<()> {
        let tip = h.height;
        match id(key)? {
            -4 => {
                let (&kind, suffix) = key[4..].split_first().context("empty Ledger key")?;
                match kind {
                    PREFIX_BLOCK if suffix.len() == 32 => self.blocks += 1,
                    PREFIX_BLOCK_HASH if value.len() == 32 => {
                        let index = read_height(suffix)?;
                        ensure!(
                            index == 0 || (h.ledger_from - 1..=tip).contains(&index),
                            "ledger height {index} outside declared NCSP range"
                        );
                        self.block_indexes += 1;
                    }
                    PREFIX_TRANSACTION if matches!(suffix.len(), 32 | 52) => {
                        if suffix.len() == 32 {
                            if let Some(record) =
                                LedgerContract::decode_transaction_confirmation(value)?
                            {
                                ensure!(record.block_index <= tip, "future NCSP transaction");
                                if let Some(tx) = record.state {
                                    ensure!(
                                        tx.try_transaction_hash()?.as_ref() == suffix,
                                        "NCSP transaction key mismatch"
                                    );
                                    // A compact store can still retain old full bodies.
                                    // Only genesis and the declared window have blocks
                                    // whose transaction references can be checked.
                                    if record.block_index == 0
                                        || record.block_index >= h.ledger_from
                                    {
                                        self.retained_bodies += 1;
                                    }
                                } else {
                                    ensure!(
                                        record.block_index < h.ledger_from
                                            && h.compact_through.is_some(),
                                        "missing transaction body within indexed NCSP history"
                                    );
                                }
                            } else {
                                ensure!(
                                    crate::sync::ncsp::state_snapshot::ledger_records::stub_height(
                                        value
                                    )? <= tip,
                                    "future NCSP conflict stub"
                                );
                            }
                        } else {
                            ensure!(
                                crate::sync::ncsp::state_snapshot::ledger_records::stub_height(
                                    value
                                )? <= tip,
                                "future conflict stub"
                            );
                        }
                    }
                    PREFIX_CURRENT_BLOCK | PREFIX_LAST_HEADER_WITH_SCRIPT if suffix.is_empty() => {}
                    _ => bail!("unexpected ledger key in indexed NCSP"),
                }
            }
            STATE_ROOT_STORAGE_ID => {
                let (&kind, suffix) = key[4..].split_first().context("empty StateService key")?;
                match kind {
                    0xf0 | 0xf4 => {
                        let height = read_height(suffix)?;
                        ensure!(height <= tip, "state record beyond indexed NCSP tip");
                        let state = record_schema::decode_state_root_record(height, value)
                            .context("malformed indexed state root")?;
                        if height == tip {
                            ensure!(
                                state.root_hash.to_string() == h.state_root,
                                "indexed tip root mismatch"
                            );
                        }
                        if kind == 0xf0 {
                            self.archive.roots += 1;
                        } else {
                            ensure!(
                                state.witness.is_some(),
                                "signed state record lacks a witness"
                            );
                            // Height keys are big-endian and strictly increasing. The
                            // receiver may need to authenticate this cursor itself.
                            self.latest_signed = Some(height);
                            self.archive.signed += 1;
                        }
                    }
                    0xf1 if h.full_state
                        && suffix.len() == 33
                        && suffix[0] == neo_mpt::NODE_KEY_PREFIX =>
                    {
                        self.archive.nodes += 1;
                    }
                    0xf2 | 0xf3 if suffix.is_empty() => {
                        let cursor =
                            record_schema::decode_cursor(value).context("invalid state cursor")?;
                        ensure!(
                            cursor <= tip && (kind != 0xf2 || cursor == tip),
                            "stale NCSP state cursor"
                        );
                    }
                    0xf6 if suffix.len() == 32 => {
                        ensure!(read_height(value)? <= tip, "invalid root height");
                    }
                    neo_execution::ledger::PREFIX_TRACEABLE_LEDGER_FLOOR if suffix.is_empty() => {
                        ensure!(
                            read_height(value)? == h.ledger_from,
                            "invalid NCSP ledger floor"
                        );
                    }
                    PREFIX_NCSP_IMPORT_IN_PROGRESS => {
                        bail!("cannot copy an unfinished NCSP restore")
                    }
                    _ => bail!("unknown or uncommitted StateService key {kind:#x} in indexed NCSP"),
                }
            }
            TemporaryStorage::ID => {
                ensure!(!self.before_huyao, "NCSP TemporaryStorage before Huyao");
                check_temporary_storage(&key[4..], value)?;
            }
            _ => {
                ensure!(
                    key.len() <= 4 + MAX_STORAGE_KEY_SIZE,
                    "indexed contract key exceeds the storage limit"
                );
            }
        }
        Ok(())
    }

    pub(super) fn finish(
        self,
        history: &mut SnapshotHistory,
        archive: Option<&dyn neo_storage::persistence::StoreSnapshot>,
    ) -> Result<commitment::Commitments> {
        let expected = u64::from(history.height - history.ledger_from) + 2;
        // The clipped v3 ledger also has one hash-only predecessor.
        // It authenticates the link into the first retained header.
        let expected_indexes = expected + u64::from(history.ledger_from > 1);
        ensure!(
            self.blocks == expected && self.block_indexes == expected_indexes,
            "indexed ledger is not complete for the specified window"
        );
        ensure!(
            self.archive.roots > 0,
            "indexed NCSP needs durable StateService records"
        );
        if history.full_state {
            // Unique ordered u32 height keys, all <= tip. A complete set
            // must include every height from genesis through the tip.
            ensure!(
                self.archive.roots == u64::from(history.height) + 1,
                "missing historical archive StateRoot"
            );
            ensure!(
                self.archive.nodes != 0,
                "indexed NCSP has no archive trie nodes"
            );
            if let Some(view) = archive {
                self.archive.verify(view)?;
            }
        }
        self.finish_indexes(history)
    }

    pub(super) fn finish_indexes(
        self,
        history: &mut SnapshotHistory,
    ) -> Result<commitment::Commitments> {
        if let Some(logs) = history.application_logs.as_mut() {
            ensure!(self.receipts > 0, "indexed NCSP has no block logs");
            logs.block_logs = Some(self.receipts);
            logs.transaction_logs = Some(self.tx_receipts);
        }
        if let Some(reads) = history.state_reads.as_mut() {
            reads.coverage = Some(
                self.reads
                    .finish(history.height)
                    .map_err(anyhow::Error::msg)?,
            );
        }
        Ok(self.digests)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history(height: u32) -> SnapshotHistory {
        SnapshotHistory {
            version: format::VERSION,
            network: 7,
            height,
            block_hash: UInt256::from([2; 32]).to_string(),
            state_root: UInt256::from([3; 32]).to_string(),
            ledger_from: 1,
            compact_through: None,
            full_state: false,
            application_logs: None,
            tokens_tracker: None,
            state_reads: None,
            source: None,
        }
    }

    #[test]
    fn state_reads_must_cover_their_rows_even_on_a_receiver_without_that_index() {
        let mut history = history(7);
        history.state_reads = Some(
            serde_json::from_value(serde_json::json!({
                "persistent":true,"retention_blocks":null
            }))
            .unwrap(),
        );
        let manifest = Manifest {
            genesis: UInt256::from([1; 32]).to_string(),
            history,
        };
        manifest.validate().unwrap();
        // One canonical S row at height 4. Only heights 2..=3 and 6..=7
        // have actually been indexed. A row in the gap is inconsistent.
        let row = [1, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 42, 1];
        let key = b"S\x00\x00\x00\x04";
        let mut ranges = vec![1, 2, 0, 0, 0];
        for h in [2u32, 3, 6, 7] {
            ranges.extend_from_slice(&h.to_le_bytes());
        }
        let setup = || {
            let mut audit = Audit {
                blocks: 8,
                block_indexes: 8,
                ..Default::default()
            };
            audit.archive.roots = 1;
            audit
        };
        let mut reported = manifest.clone();
        assert!(setup().finish(&mut reported.history, None).is_err());
        let mut valid = setup();
        valid
            .observe(&manifest, Section::Reads, b"R", &ranges)
            .unwrap();
        valid
            .observe(&manifest, Section::Reads, b"S\x00\x00\x00\x07", &row)
            .unwrap();
        valid.finish(&mut reported.history, None).unwrap();
        let summary = reported
            .history
            .state_reads
            .as_ref()
            .unwrap()
            .coverage
            .unwrap();
        assert_eq!(
            (
                summary.continuous_from,
                summary.covered_blocks,
                summary.ranges
            ),
            (6, 4, 2)
        );
        // Derived facts can only be written to the local record, never
        // accepted as claims by a package producer.
        assert!(reported.validate().is_err());
        assert!(
            !serde_json::to_string(&manifest)
                .unwrap()
                .contains("coverage")
        );
        let mut audit = Audit::default();
        audit
            .observe(&manifest, Section::Reads, b"R", &ranges)
            .unwrap();
        let err = audit
            .observe(&manifest, Section::Reads, key, &row)
            .unwrap_err();
        assert!(
            err.to_string().contains("outside completed ranges"),
            "{err:#}"
        );
        let mut missing = Audit::default();
        let err = missing
            .observe(&manifest, Section::Reads, key, &row)
            .unwrap_err();
        assert!(err.to_string().contains("missing state-reads"), "{err:#}");
    }

    fn temporary_key(prefix: u8, user_len: usize) -> Vec<u8> {
        let mut key = TemporaryStorage::ID.to_le_bytes().to_vec();
        key.push(prefix);
        if prefix == 2 {
            key.extend_from_slice(&123_456u64.to_be_bytes());
        }
        key.extend_from_slice(&42i32.to_le_bytes());
        key.resize(key.len() + user_len, 0x33);
        key
    }

    #[test]
    fn temporary_storage_internal_keys_fit_the_native_layout() {
        let h = history(100);
        let mut audit = Audit::default();
        let mut value = 123_456u64.to_be_bytes().to_vec();
        for len in [0, 51, 52, 59, 60, 64] {
            let record = temporary_key(1, len);
            let expiry = temporary_key(2, len);
            assert_eq!(record.len(), 9 + len);
            assert_eq!(expiry.len(), 17 + len);
            audit.check_primary(&h, &record, &value).unwrap();
            audit.check_primary(&h, &expiry, &[]).unwrap();
        }
        value.resize(8 + 65_535, 0x55);
        audit
            .check_primary(&h, &temporary_key(1, 64), &value)
            .unwrap();
    }

    #[test]
    fn temporary_storage_rejects_bad_shapes_without_widening_other_keys() {
        let h = history(100);
        let mut audit = Audit::default();
        let stamp = 123_456u64.to_be_bytes();
        let record = temporary_key(1, 0);
        let expiry = temporary_key(2, 0);
        assert!(audit.check_primary(&h, &record[..8], &stamp).is_err());
        assert!(audit.check_primary(&h, &record, &stamp[..7]).is_err());
        assert!(
            audit
                .check_primary(&h, &record, &vec![0; 8 + 65_536])
                .is_err()
        );
        assert!(audit.check_primary(&h, &expiry[..16], &[]).is_err());
        assert!(audit.check_primary(&h, &expiry, &[0]).is_err());
        assert!(
            audit
                .check_primary(&h, &temporary_key(3, 0), &stamp)
                .is_err()
        );
        assert!(
            audit
                .check_primary(&h, &temporary_key(1, 65), &stamp)
                .is_err()
        );
        assert!(audit.check_primary(&h, &temporary_key(2, 65), &[]).is_err());
        let mut other = temporary_key(2, 64);
        other[..4].copy_from_slice(&42i32.to_le_bytes());
        audit.check_primary(&h, &other[..68], &[]).unwrap();
        assert!(audit.check_primary(&h, &other[..69], &[]).is_err());
    }

    #[test]
    fn temporary_storage_follows_the_configured_huyao_height() {
        let mut settings = ProtocolSettings::default();
        settings.hardforks.insert(Hardfork::HfHuyao, 100);
        let stamp = 123_456u64.to_be_bytes();
        for height in [99, 100, 101] {
            let h = history(height);
            let mut audit = Audit::for_chain(&settings, height);
            for len in [0, 64] {
                let record = temporary_key(1, len);
                let expiry = temporary_key(2, len);
                assert_eq!(
                    audit.check_primary(&h, &record, &stamp).is_ok(),
                    height >= 100
                );
                assert_eq!(audit.check_primary(&h, &expiry, &[]).is_ok(), height >= 100);
                // Inspection does not infer a hardfork schedule from the network magic.
                Audit::default().check_primary(&h, &record, &stamp).unwrap();
                Audit::default().check_primary(&h, &expiry, &[]).unwrap();
            }
            audit.check_primary(&h, &42i32.to_le_bytes(), &[]).unwrap();
        }
        settings.hardforks.remove(&Hardfork::HfHuyao);
        assert!(
            Audit::for_chain(&settings, 101)
                .check_primary(&history(101), &temporary_key(1, 0), &stamp)
                .is_err()
        );
    }

    #[test]
    fn future_32_byte_conflict_stub_is_rejected() {
        let mut audit = Audit::default();
        let h = history(6);
        let mut key = (-4i32).to_le_bytes().to_vec();
        key.push(PREFIX_TRANSACTION);
        key.extend_from_slice(&[0x55; 32]);
        let future_stub = [0x41, 1, 0x21, 1, 10];
        assert!(audit.check_primary(&h, &key, &future_stub).is_err());
        let ok_stub = [0x41, 1, 0x21, 1, 6];
        audit.check_primary(&h, &key, &ok_stub).unwrap();
    }
}
