//! Offline logical ApplicationLogs rows for role snapshots.

use super::*;

impl ApplicationLogsService {
    /// Identifies a block receipt by its exact logical key, without decoding its value.
    #[must_use]
    pub fn snapshot_block_hash(key: &[u8]) -> Option<UInt256> {
        UInt256::from_bytes(key.strip_prefix(&[Self::PREFIX_BLOCK])?).ok()
    }

    /// Identifies a transaction receipt by its exact logical key.
    #[must_use]
    pub fn snapshot_transaction_hash(key: &[u8]) -> Option<UInt256> {
        UInt256::from_bytes(key.strip_prefix(&[Self::PREFIX_TX])?).ok()
    }

    /// An unexecuted NCSP boundary is metadata and never counts as a block log.
    #[must_use]
    pub fn snapshot_anchor(key: &[u8], value: &[u8]) -> Option<(u32, UInt256)> {
        if key == [Self::PREFIX_NCSP_ANCHOR] {
            Self::decode_durable_cursor(value)
        } else {
            None
        }
    }

    /// Validates one logical row before offline transfer. A receipt carries a
    /// container hash, not a height. Its membership in the chain must be
    /// checked separately against the ledger.
    pub fn verify_snapshot_record(key: &[u8], value: &[u8], tip: u32) -> Result<(), String> {
        match key {
            [Self::PREFIX_BLOCK | Self::PREFIX_TX, ..] => {
                let hash = Self::snapshot_block_hash(key)
                    .or_else(|| Self::snapshot_transaction_hash(key))
                    .ok_or("invalid ApplicationLogs receipt key")?;
                let log =
                    Self::decode_log_payload(value).ok_or("unreadable ApplicationLogs receipt")?;
                Self::check_log_identity(&log, key[0], &hash).map_err(|err| err.to_string())?;
                let executions = log["executions"]
                    .as_array()
                    .ok_or("missing ApplicationLogs executions array")?;
                if (key[0] == Self::PREFIX_TX && executions.is_empty())
                    || !executions.iter().all(Value::is_object)
                {
                    return Err("invalid ApplicationLogs executions".into());
                }
            }
            [Self::PREFIX_HEIGHT_INDEX, a, b, c, d] => {
                let height = u32::from_be_bytes([*a, *b, *c, *d]);
                if height > tip {
                    return Err(format!(
                        "ApplicationLogs index at {height} exceeds tip {tip}"
                    ));
                }
                if Self::decode_height_index(value).is_none() {
                    return Err(format!("invalid ApplicationLogs index at {height}"));
                }
            }
            [Self::PREFIX_DURABLE_CURSOR] => {
                if Self::decode_durable_cursor(value).is_none_or(|(height, _)| height != tip) {
                    return Err(format!("expected ApplicationLogs cursor at tip {tip}"));
                }
            }
            [Self::PREFIX_NCSP_ANCHOR] => {
                if Self::snapshot_anchor(key, value).is_none_or(|(height, _)| height >= tip) {
                    return Err(format!("expected unexecuted NCSP anchor below tip {tip}"));
                }
            }
            [Self::PREFIX_COMMITTED_GAP] => {
                return Err("ApplicationLogs has a committed gap".into());
            }
            _ => return Err("invalid ApplicationLogs snapshot key".into()),
        }
        Ok(())
    }

    /// Checks one offline tip in a single committed view. Unlike ordinary
    /// startup, a role snapshot needs an exact watermark and actual receipts.
    /// This does not certify coverage of earlier blocks.
    pub fn verify_snapshot_tip(
        &self,
        height: u32,
        hash: &UInt256,
        transactions: &[UInt256],
    ) -> Result<(), String> {
        let snapshot = self.store.try_snapshot().map_err(|err| err.to_string())?;
        if let Some(missing) = Self::gap_height_in(snapshot.as_ref()) {
            return Err(format!("ApplicationLogs has a gap at height {missing}"));
        }
        let anchor = [Self::PREFIX_NCSP_ANCHOR];
        if let Some(value) = snapshot.try_get_bytes(&anchor) {
            Self::verify_snapshot_record(&anchor, &value, height)?;
        }
        // Only pre-cursor stores may use the highest retained height index.
        // A malformed or mismatched explicit cursor must never fall back.
        let watermark = match snapshot.try_get_bytes(&[Self::PREFIX_DURABLE_CURSOR]) {
            Some(value) => Self::decode_durable_cursor(&value),
            None => Self::scan_highest_height_index(snapshot.as_ref()),
        };
        if watermark != Some((height, *hash)) {
            return Err(format!(
                "ApplicationLogs watermark does not match tip {height}"
            ));
        }
        Self::verify_snapshot_receipts(snapshot.as_ref(), height, hash, transactions, true)
    }

    /// Check the receipts required by a block in a quiescent store. The
    /// indexed snapshot visitor has already decoded every log individually,
    /// so a range scan only needs to verify references and height indexes.
    pub fn check_snapshot_block(
        snapshot: &dyn neo_storage::persistence::StoreSnapshot,
        height: u32,
        hash: &UInt256,
        transactions: &[UInt256],
    ) -> Result<(), String> {
        Self::verify_snapshot_receipts(snapshot, height, hash, transactions, false)
    }

    fn verify_snapshot_receipts(
        snapshot: &dyn neo_storage::persistence::StoreSnapshot,
        height: u32,
        hash: &UInt256,
        transactions: &[UInt256],
        decode: bool,
    ) -> Result<(), String> {
        if let Some(value) = snapshot.try_get_bytes(&Self::height_index_key(height))
            && Self::decode_height_index(&value)
                .is_none_or(|(block, txs)| block != *hash || txs != transactions)
        {
            return Err(format!(
                "ApplicationLogs height index differs from block {height}"
            ));
        }
        for (prefix, id) in std::iter::once((Self::PREFIX_BLOCK, hash))
            .chain(transactions.iter().map(|tx| (Self::PREFIX_TX, tx)))
        {
            let mut key = Self::block_log_key(id);
            key[0] = prefix;
            let value = snapshot
                .try_get_bytes(&key)
                .ok_or_else(|| format!("missing ApplicationLogs receipt for {id}"))?;
            if decode {
                Self::verify_snapshot_record(&key, &value, height)?;
            }
        }
        Ok(())
    }

    /// Refreshes a quiescent service after the caller has validated every row,
    /// replaced the offline store and durably flushed it. Never discards a
    /// pending online batch or an importer's staged records.
    pub fn reload_snapshot(
        &self,
        height: u32,
        hash: &UInt256,
        transactions: &[UInt256],
    ) -> Result<(), String> {
        let unit = self.unit.lock();
        let batch = self.snapshot.lock();
        let mut accepted = self.accepted.lock();
        if unit.is_some()
            || batch.is_some()
            || accepted.session_active
            || !accepted.records.is_empty()
            || accepted.pending_watermark.is_some()
        {
            return Err("cannot reload ApplicationLogs with pending writes".into());
        }
        self.verify_snapshot_tip(height, hash, transactions)?;
        *accepted = AcceptedLogs {
            byte_cap: accepted.byte_cap,
            ..AcceptedLogs::default()
        };
        self.failed_staging.store(0, Ordering::Release);
        self.committed_gap.store(0, Ordering::Release);
        self.last_indexed_height
            .store(u64::from(height) + 1, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_storage::persistence::providers::MemoryStore;

    type Logs = ApplicationLogsService;

    fn service() -> Logs {
        Logs::new(
            ApplicationLogsSettings::default(),
            Arc::new(MemoryStore::new()),
        )
    }

    fn put(logs: &Logs, key: Vec<u8>, value: Vec<u8>) {
        let mut snapshot = logs.store.snapshot();
        let writer = Arc::get_mut(&mut snapshot).unwrap();
        writer.put(key, value).unwrap();
        writer.try_commit().unwrap();
    }

    fn tx_key(hash: &UInt256) -> Vec<u8> {
        let mut key = Logs::block_log_key(hash);
        key[0] = Logs::PREFIX_TX;
        key.to_vec()
    }

    #[test]
    fn snapshot_receipts_check_raw_and_compressed_identities_and_legacy_logs() {
        let hash = UInt256::from([17; 32]);
        let block = Logs::block_log_key(&hash);
        let tx = tx_key(&hash);
        assert_eq!(Logs::snapshot_block_hash(&block), Some(hash));
        assert_eq!(Logs::snapshot_transaction_hash(&tx), Some(hash));
        assert_eq!(Logs::snapshot_transaction_hash(&block), None);
        assert_eq!(Logs::snapshot_block_hash(&tx), None);

        let verify = Logs::verify_snapshot_record;
        let empty = br#"{"executions":[]}"#;
        verify(&block, empty, 7).unwrap();
        assert!(verify(&tx, empty, 7).is_err());
        let legacy = br#"{"executions":[{"vmstate":"FAULT"}]}"#;
        verify(&tx, legacy, 7).unwrap();
        let raw = serde_json::to_vec(&serde_json::json!({
            "txid": hash.to_string(),
            "executions": [{"vmstate":"HALT", "stack":["x".repeat(512)]}]
        }))
        .unwrap();
        let compressed = Logs::encode_log_payload(raw.clone());
        assert!(compressed.starts_with(&Logs::ZSTD_MAGIC));
        for value in [raw, compressed] {
            verify(&tx, &value, 7).unwrap();
            assert!(verify(&block, &value, 7).is_err());
            assert!(verify(&tx_key(&UInt256::zero()), &value, 7).is_err());
        }
        for bad in [
            Logs::ZSTD_MAGIC.as_slice(),
            b"invalid",
            br#"{}"#,
            br#"{"executions":[null]}"#,
        ] {
            assert!(verify(&tx, bad, 7).is_err());
        }
        for key in [&tx[..32], &[], &[0x46]] {
            assert!(verify(key, legacy, 7).is_err());
        }
    }

    #[test]
    fn snapshot_metadata_checks_height_lengths_gap_and_unexecuted_anchor() {
        let hash = UInt256::from([1; 32]);
        let tip = 256;
        let verify = Logs::verify_snapshot_record;
        let key = Logs::height_index_key(tip);
        let mut index = Logs::encode_height_index(&hash, &[UInt256::zero()]);
        verify(&key, &index, tip).unwrap();
        assert!(verify(&key, &index, tip - 1).is_err());
        assert!(verify(&key[..4], &index, tip).is_err());
        index.pop();
        assert!(verify(&key, &index, tip).is_err());

        let cursor = Logs::encode_durable_cursor(tip, &hash);
        let anchor = [Logs::PREFIX_NCSP_ANCHOR];
        let watermark = Logs::durable_cursor_key();
        verify(&watermark, &cursor, tip).unwrap();
        assert!(verify(&watermark, &cursor, tip - 1).is_err());
        assert!(verify(&watermark, &cursor[1..], tip).is_err());
        assert!(verify(&[Logs::PREFIX_DURABLE_CURSOR, 1], &cursor, tip).is_err());
        verify(&anchor, &cursor, tip + 1).unwrap();
        assert_eq!(Logs::snapshot_anchor(&anchor, &cursor), Some((tip, hash)));
        assert_eq!(Logs::snapshot_anchor(&watermark, &cursor), None);
        assert!(verify(&anchor, &cursor, tip).is_err());
        assert!(verify(&anchor, &cursor, tip - 1).is_err());
        assert!(verify(&[Logs::PREFIX_COMMITTED_GAP], &tip.to_be_bytes(), tip).is_err());
    }

    #[test]
    fn snapshot_reload_requires_complete_tip_and_respects_legacy_index_order() {
        let logs = service();
        let hash = UInt256::from([1; 32]);
        let txs = [UInt256::from([2; 32]), UInt256::from([3; 32])];
        let tip = 42;
        let reload = || logs.reload_snapshot(tip, &hash, &txs);
        put(
            &logs,
            Logs::block_log_key(&hash).to_vec(),
            br#"{"executions":[]}"#.to_vec(),
        );
        for tx in txs {
            put(
                &logs,
                tx_key(&tx),
                br#"{"executions":[{"vmstate":"HALT"}]}"#.to_vec(),
            );
        }
        assert!(reload().is_err(), "receipts without a watermark");
        let index = Logs::height_index_key(tip);
        put(
            &logs,
            index.clone(),
            Logs::encode_height_index(&hash, &[txs[1], txs[0]]),
        );
        assert!(reload().is_err(), "reversed pruning index");
        put(&logs, index, Logs::encode_height_index(&hash, &txs));
        put(
            &logs,
            vec![Logs::PREFIX_NCSP_ANCHOR],
            Logs::encode_durable_cursor(tip - 1, &UInt256::zero()),
        );
        assert_eq!(logs.last_indexed_height(), None);
        reload().unwrap();
        assert_eq!(logs.last_indexed_height(), Some(tip));
        assert_eq!(logs.watermark(), Some((tip, hash)));

        let cursor = Logs::durable_cursor_key();
        for invalid in [
            vec![1],
            Logs::encode_durable_cursor(tip, &UInt256::zero()),
            Logs::encode_durable_cursor(tip - 1, &hash),
        ] {
            put(&logs, cursor.clone(), invalid);
            assert!(reload().is_err(), "explicit bad cursor must not fall back");
        }
        put(&logs, cursor, Logs::encode_durable_cursor(tip, &hash));
        reload().unwrap();
        put(
            &logs,
            vec![Logs::PREFIX_NCSP_ANCHOR],
            Logs::encode_durable_cursor(tip, &hash),
        );
        assert!(reload().is_err(), "unexecuted anchor at the claimed tip");
    }

    #[test]
    fn snapshot_reload_does_not_publish_missing_unreadable_or_gapped_logs() {
        let logs = service();
        let hash = UInt256::from([1; 32]);
        let tx = UInt256::from([2; 32]);
        let reload = || logs.reload_snapshot(u32::MAX, &hash, &[tx]);
        put(
            &logs,
            Logs::durable_cursor_key(),
            Logs::encode_durable_cursor(u32::MAX, &hash),
        );
        assert!(reload().is_err());
        put(
            &logs,
            Logs::block_log_key(&hash).to_vec(),
            br#"{"executions":[]}"#.to_vec(),
        );
        assert!(reload().is_err());
        put(&logs, tx_key(&tx), vec![0xff]);
        assert!(reload().is_err());
        put(
            &logs,
            tx_key(&tx),
            br#"{"executions":[{"vmstate":"FAULT"}]}"#.to_vec(),
        );
        logs.begin_import_session();
        assert!(reload().is_err());
        assert!(logs.import_session_active());
        logs.end_import_session().unwrap();
        assert_eq!(logs.last_indexed_height(), None);
        logs.note_gap(3);
        reload().unwrap();
        assert_eq!(logs.gap_height(), None);
        assert_eq!(logs.last_indexed_height(), Some(u32::MAX));
        put(
            &logs,
            vec![Logs::PREFIX_COMMITTED_GAP],
            2u32.to_be_bytes().to_vec(),
        );
        assert!(reload().is_err(), "persisted gap must not be cleared");
    }
}
