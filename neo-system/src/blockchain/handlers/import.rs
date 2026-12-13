use super::*;
use rayon::prelude::*;

impl Blockchain {
    pub(in crate::blockchain) fn handle_headers(&self, headers: Vec<Arc<Block>>) {
        if headers.is_empty() {
            return;
        }

        let Some(context) = &self.system_context else {
            return;
        };

        let header_cache = context.header_cache();
        let store_cache = context.store_cache();
        let settings = context.settings();
        let current_height = context.ledger().current_height();
        let header_height = header_cache
            .last()
            .map_or(current_height, |header| header.index());

        // Collect the contiguous run that extends the header chain. Each header
        // is the predecessor of the next one, so the whole run can be verified
        // before any of it enters the cache.
        let mut run: Vec<Header> = Vec::with_capacity(headers.len());
        for block in headers {
            let header = block.to_payload_block().header;
            let index = header.index();
            let expected = run
                .last()
                .map_or(header_height, |previous| previous.index())
                .saturating_add(1);
            // Headers already known are skipped; a gap waits for the missing ones.
            if index < expected {
                continue;
            }
            if index > expected {
                break;
            }
            run.push(header);
        }
        if run.is_empty() {
            return;
        }

        let started = std::time::Instant::now();
        // Witness verification is one signature check per header and does not
        // depend on its neighbours, so the run is spread over the thread pool.
        // The first header is checked against the cached tip (or the store when
        // the cache is empty), the rest against the header before them.
        let cached_prev = header_cache.last();
        if cached_prev.is_none() {
            tracing::debug!(
                target: "neo",
                index = run[0].index(),
                "header_cache empty, falling back to full verification"
            );
        }
        let settings = settings.as_ref();
        let (fee_height, exec_fee_factor) =
            neo_ledger::header_witness_fee_params(store_cache.data_cache(), settings);
        let verified: Vec<bool> = run
            .par_iter()
            .enumerate()
            .map(|(position, header)| match position.checked_sub(1) {
                Some(previous) => neo_ledger::verify_header_after_with_fee(
                    &run[previous],
                    header,
                    settings,
                    &store_cache,
                    fee_height,
                    exec_fee_factor,
                ),
                None => match &cached_prev {
                    Some(previous) => neo_ledger::verify_header_after_with_fee(
                        previous,
                        header,
                        settings,
                        &store_cache,
                        fee_height,
                        exec_fee_factor,
                    ),
                    None => neo_ledger::verify_header(header, settings, &store_cache),
                },
            })
            .collect();
        self.pipeline_perf.headers(started.elapsed());

        // The chain only grows up to the first header that failed, exactly as
        // if the run had been verified one header at a time.
        for (header, ok) in run.into_iter().zip(verified) {
            if !ok || !header_cache.add(header) {
                break;
            }
        }
    }

    pub(in crate::blockchain) async fn handle_import(&self, import: Import, ctx: &ActorContext) {
        let Some(context) = &self.system_context else {
            tracing::debug!(target: "neo", "import requested before system context attached");
            if let Some(sender) = ctx.sender() {
                let _ = sender.tell(ImportResult::failed(None, ImportError::SystemUnavailable));
            }
            return;
        };

        let settings = context.settings();
        let store_cache = context.store_cache();
        let ledger_contract = LedgerContract::new();
        let mut current_height = ledger_contract
            .current_index(&store_cache)
            .unwrap_or_else(|_| context.ledger().current_height());

        // The reported result must never run ahead of the durable store: a block
        // only becomes the "last committed block" after persistence succeeded.
        let mut last_committed: Option<Arc<Block>> = None;
        let mut failure: Option<ImportError> = None;
        for block in import.blocks {
            let index = block.index();
            match classify_import_block(current_height, index) {
                ImportDisposition::AlreadySeen => continue,
                ImportDisposition::FutureGap => {
                    tracing::warn!(
                        target: "neo",
                        expected = current_height + 1,
                        actual = index,
                        "import block out of sequence"
                    );
                    failure = Some(ImportError::FutureGap {
                        index,
                        expected: current_height.saturating_add(1),
                    });
                    break;
                }
                ImportDisposition::NextExpected => {}
            }

            // Body integrity is enforced for every imported block. A trusted
            // import (`verify == false`) skips *header* verification, as C#
            // `Blockchain.OnImport(blocks, verify: false)` does; it does not
            // skip checking that the supplied body is the one the header
            // commits to. Import carries already-typed blocks, so nothing else
            // guarantees they went through the wire decoder.
            let payload_block = match neo_ledger::verify_execution_block_integrity(&block) {
                Ok(payload_block) => payload_block,
                Err(error) => {
                    tracing::warn!(
                        target: "neo",
                        height = index,
                        %error,
                        "import block failed body integrity check"
                    );
                    failure = Some(ImportError::VerificationFailure { index });
                    break;
                }
            };

            if import.verify
                && !neo_ledger::verify_block(&payload_block, settings.as_ref(), &store_cache)
            {
                tracing::warn!(
                    target: "neo",
                    height = index,
                    "import block failed verification"
                );
                failure = Some(ImportError::VerificationFailure { index });
                break;
            }

            if !self.persist_block_via_system(&block) {
                tracing::warn!(
                    target: "neo",
                    height = index,
                    "stopping import after block persist failure"
                );
                failure = Some(ImportError::PersistenceFailure { index });
                break;
            }

            // Durable commit confirmed: only now may the import advance.
            last_committed = Some(Arc::clone(&block));
            self.handle_persist_completed(PersistCompleted {
                block: block.clone(),
            })
            .await;
            current_height = index;
        }

        let result = match (last_committed, failure) {
            (block, Some(error)) => ImportResult::failed(block, error),
            (Some(block), None) => ImportResult::succeeded(block),
            // Every requested block was already present: nothing new to report.
            (None, None) => ImportResult::failed(None, ImportError::AlreadyComplete),
        };

        if let Some(sender) = ctx.sender() {
            let _ = sender.tell(result);
        }
    }
}
