use super::*;
impl CommittingHandler for ApplicationLogsService {
    fn run_during_fast_sync(&self) -> bool {
        // `.acc` import enables fast sync. Application logs are the behaviour
        // oracle for that import, so this handler must still run.
        true
    }

    fn requires_ledger_writes_visible_in_snapshot(&self) -> bool {
        // This handler only serialises the receipts it is handed; it never
        // reads `LedgerContract` keys from the committing snapshot.
        false
    }

    fn blockchain_committing_handler(
        &self,
        system: Option<&NeoSystem>,
        block: &ExecutionBlock,
        _snapshot: &PersistenceDataCache,
        application_executed_list: &[ApplicationExecuted],
    ) {
        if self.disabled.load(Ordering::Relaxed) {
            return;
        }
        let Some(system) = system else {
            return;
        };
        if system.settings().network != self.settings.network {
            return;
        }
        let result = panic::catch_unwind(AssertUnwindSafe(|| -> Result<(), String> {
            self.start_batch();

            let block_hash = block.hash();
            let block_log = self.block_log_json(&block_hash, application_executed_list);
            self.write_log(Self::PREFIX_BLOCK, &block_hash, block_log)?;

            let track_height_index = self.retention_blocks().is_some();
            let mut tx_hashes = Vec::new();
            for exec in application_executed_list {
                let Some(tx) = exec.transaction.as_ref() else {
                    continue;
                };
                let tx_hash = tx.hash();
                let tx_log = self.transaction_log_json(&tx_hash, exec);
                self.write_log(Self::PREFIX_TX, &tx_hash, tx_log)?;
                if track_height_index {
                    tx_hashes.push(tx_hash);
                }
            }
            if track_height_index {
                self.write_height_index(block.index(), &block_hash, &tx_hashes)?;
            }
            // Only advance the block watermark after every block/tx/index write
            // has staged cleanly, so a mid-block failure never advances the cursor.
            self.note_block_boundary(block.index(), block_hash);
            Ok(())
        }));
        match result {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                self.discard_staged_batch(block.index());
                self.handle_error(&err, "committing");
            }
            Err(payload) => {
                self.discard_staged_batch(block.index());
                self.handle_panic(payload, "committing");
            }
        }
    }
}

impl CommittedHandler for ApplicationLogsService {
    fn needs_runtime_block_cache_on_commit(&self) -> bool {
        false
    }

    fn blockchain_committed_handler(&self, system: Option<&NeoSystem>, block: &ExecutionBlock) {
        if self.disabled.load(Ordering::Relaxed) {
            return;
        }
        let Some(system) = system else {
            return;
        };
        if system.settings().network != self.settings.network {
            return;
        }
        if self.failed_staging.swap(0, Ordering::AcqRel) == u64::from(block.index()) + 1 {
            self.note_gap(block.index());
            return;
        }
        let result = panic::catch_unwind(AssertUnwindSafe(|| self.commit_batch()));
        match result {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                self.note_gap(block.index());
                self.handle_error(&err, "committed");
            }
            Err(payload) => {
                self.note_gap(block.index());
                self.handle_panic(payload, "committed");
            }
        }
    }
}
