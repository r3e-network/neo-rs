//! Startup observations from one committed ApplicationLogs snapshot.

use super::*;

/// Receipt coverage for a specific ledger tip. Earlier heights are not scanned.
#[derive(Debug, PartialEq, Eq)]
pub struct ApplicationLogsTip {
    /// Persisted cursor, including the legacy height-index fallback.
    pub watermark: Option<(u32, UInt256)>,
    /// A verified NCSP import ended at this exact height and hash without replay.
    pub unexecuted_anchor: bool,
    /// The block log is readable and contains an executions array.
    pub block_available: bool,
    /// First missing or unreadable transaction receipt, if the block log exists.
    pub missing_transaction: Option<UInt256>,
}

impl ApplicationLogsService {
    /// Records a verified NCSP snapshot boundary without publishing a receipt
    /// or advancing the index. The import rollback clears this key with the logs.
    pub fn record_ncsp_anchor(&self, height: u32, hash: &UInt256) -> Result<(), String> {
        let mut snapshot = self.store.try_snapshot().map_err(|err| err.to_string())?;
        with_exclusive_snapshot(&mut snapshot, "ApplicationLogs NCSP anchor", |write| {
            write
                .put(
                    vec![Self::PREFIX_NCSP_ANCHOR],
                    Self::encode_durable_cursor(height, hash),
                )
                .map_err(|err| err.to_string())?;
            write.try_commit().map_err(|err| err.to_string())
        })?;
        drop(snapshot);
        match self.store.try_flush_durable() {
            Ok(()) => Ok(()),
            // Memory stores have no durable flush. A supported backend must
            // confirm persistence before the NCSP import sentinel is cleared.
            Err(neo_storage::StorageError::InvalidOperation { .. })
                if !self.store.supports_durable_writes() =>
            {
                Ok(())
            }
            Err(err) => Err(err.to_string()),
        }
    }

    /// Checks the tip block and its transaction logs in one view. A malformed
    /// cursor is an error here, even if a retained height index is also present.
    pub fn inspect_tip(
        &self,
        height: u32,
        hash: &UInt256,
        transactions: &[UInt256],
    ) -> neo_storage::StorageResult<ApplicationLogsTip> {
        let snapshot = self.store.try_snapshot()?;
        if let Some(missing) = Self::gap_height_in(snapshot.as_ref()) {
            return Err(neo_storage::StorageError::invalid_operation(format!(
                "application logs coverage is incomplete from height {missing}"
            )));
        }
        let watermark = match snapshot.try_get_bytes(&[Self::PREFIX_DURABLE_CURSOR]) {
            Some(raw) => Some(Self::decode_durable_cursor(&raw).ok_or_else(|| {
                neo_storage::StorageError::serialization("malformed ApplicationLogs cursor")
            })?),
            None => Self::scan_highest_height_index(snapshot.as_ref()),
        };
        let unexecuted_anchor = snapshot
            .try_get_bytes(&[Self::PREFIX_NCSP_ANCHOR])
            .as_deref()
            .and_then(Self::decode_durable_cursor)
            == Some((height, *hash));
        let block_available = Self::read_checked_log(snapshot.as_ref(), Self::PREFIX_BLOCK, hash)?
            .is_some_and(|log| log["executions"].is_array());
        let mut missing_transaction = None;
        if block_available {
            // Decode one receipt at a time. Presence of a key alone does not
            // tell us that the exchange can actually read the receipt.
            for tx_hash in transactions {
                let log = Self::read_checked_log(snapshot.as_ref(), Self::PREFIX_TX, tx_hash)?;
                if log
                    .as_ref()
                    .and_then(|log| log["executions"].as_array())
                    .is_none_or(Vec::is_empty)
                {
                    missing_transaction = Some(*tx_hash);
                    break;
                }
            }
        }
        Ok(ApplicationLogsTip {
            watermark,
            unexecuted_anchor,
            block_available,
            missing_transaction,
        })
    }
}
